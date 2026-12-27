use query_grammar::{Delimiter, SpatialPredicateKind, UserInputAst, UserInputBound, UserInputLeaf};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, EmptyQuery, Occur, Query,
};
use tantivy::schema::{Field, FieldType, Schema};
use tantivy::tokenizer::TokenizerManager;
use tantivy::{query_grammar as ordinary, Index, Score};

use super::{
    ExistsPlan, PlanNode, QueryParserError, RowPredicate, SpatialExecutor, SpatialPredicate,
    SpatialQuery, SpatialRelation,
};
use crate::fuzzy;

/// Resolves Riffle query syntax against an index schema.
pub struct QueryParser {
    schema: Schema,
    ordinary: tantivy::query::QueryParser,
    conjunction_by_default: bool,
    tokenizers: TokenizerManager,
    families: std::collections::HashMap<Field, (fuzzy::Fields, usize)>,
    scope_filter: Option<Box<dyn Query>>,
}

/// A ranked operation is available only for a locally fuzzy root.
/// Both variants project to membership; neither exposes approximate postings.
#[derive(Debug)]
pub enum QueryPlan {
    Ordinary(Box<dyn Query>),
    Fuzzy(fuzzy::Plan),
}

impl QueryPlan {
    pub fn into_query(self) -> Box<dyn Query> {
        match self {
            Self::Ordinary(query) => query,
            Self::Fuzzy(plan) => plan.into_query(),
        }
    }
}

struct Scope {
    node: Node,
    fuzzy: Option<fuzzy::Prepared>,
    filter: Option<Box<dyn Query>>,
}

impl Scope {
    fn compile(self, simplify: bool) -> QueryPlan {
        let mut query = if simplify {
            self.node.simplify().compile()
        } else {
            self.node.compile()
        };
        if let Some(filter) = self.filter {
            query = Box::new(BooleanQuery::intersection(vec![
                query,
                Box::new(ConstScoreQuery::new(filter, 0.0)),
            ]));
        }
        match self.fuzzy {
            None => QueryPlan::Ordinary(query),
            Some(fuzzy) => QueryPlan::Fuzzy(fuzzy.compile(Some(query))),
        }
    }
}

enum Node {
    Omitted,
    Query(Box<dyn Query>),
    Clause(Vec<(Occur, Node)>),
    Boost(Box<Node>, Score),
    Join {
        field: Field,
        relation: SpatialRelation,
        inner: Box<Scope>,
    },
}

impl Node {
    fn all_negative(&self) -> bool {
        match self {
            Self::Omitted => true,
            Self::Query(_) | Self::Join { .. } => false,
            Self::Boost(child, _) => child.all_negative(),
            Self::Clause(children) => children
                .iter()
                .all(|(occur, child)| *occur == Occur::MustNot || child.all_negative()),
        }
    }

    fn make_non_negative(&mut self) {
        match self {
            Self::Omitted => {
                *self = Self::Clause(vec![(Occur::Should, Self::Query(Box::new(AllQuery)))]);
            }
            Self::Clause(children) => {
                children.push((Occur::Should, Self::Query(Box::new(AllQuery))))
            }
            Self::Boost(child, _) => child.make_non_negative(),
            Self::Query(_) | Self::Join { .. } => {}
        }
    }

    fn simplify(self) -> Self {
        let Self::Clause(children) = self else {
            return self;
        };
        let mut simplified = Vec::new();
        for (occur, child) in children {
            match child.simplify() {
                Self::Omitted if occur != Occur::MustNot => {}
                Self::Clause(children)
                    if occur != Occur::MustNot
                        && children.iter().all(|(other, _)| *other == occur) =>
                {
                    simplified.extend(children);
                }
                child => simplified.push((occur, child)),
            }
        }
        Self::Clause(simplified)
    }

    fn trim(self) -> Option<Self> {
        match self {
            Self::Omitted => None,
            Self::Clause(children) => {
                let children: Vec<_> = children
                    .into_iter()
                    .filter_map(|(occur, child)| child.trim().map(|child| (occur, child)))
                    .collect();
                (!children.is_empty()).then_some(Self::Clause(children))
            }
            // Boosts preserve an omitted operand until executable conversion.
            node => Some(node),
        }
    }

    fn contains_join(&self) -> bool {
        match self {
            Self::Join { .. } => true,
            Self::Clause(children) => children.iter().any(|(_, child)| child.contains_join()),
            Self::Boost(child, _) => child.contains_join(),
            Self::Omitted | Self::Query(_) => false,
        }
    }

    fn compile(self) -> Box<dyn Query> {
        self.compile_with_filters(&[])
    }

    fn compile_with_filters(self, outer_filters: &[Box<dyn Query>]) -> Box<dyn Query> {
        match self.trim() {
            None => Box::new(EmptyQuery),
            Some(Self::Query(query)) => query,
            Some(Self::Boost(child, boost)) => Box::new(BoostQuery::new(
                child.compile_with_filters(outer_filters),
                boost,
            )),
            Some(Self::Join {
                field,
                relation,
                inner,
            }) => {
                let outer: Box<dyn Query> = if outer_filters.is_empty() {
                    Box::new(AllQuery)
                } else {
                    Box::new(BooleanQuery::new(
                        outer_filters
                            .iter()
                            .map(|query| (Occur::Must, query.box_clone()))
                            .collect(),
                    ))
                };
                Box::new(SpatialExecutor::new(PlanNode::Join {
                    field,
                    outer: Box::new(PlanNode::Query(outer)),
                    inner: Box::new(PlanNode::Query(inner.compile(true).into_query())),
                    relation,
                }))
            }
            Some(Self::Clause(children)) => {
                let mut queries = Vec::with_capacity(children.len());
                let mut deferred = Vec::new();
                for (occur, child) in children {
                    let query = if child.contains_join() {
                        deferred.push((queries.len(), child));
                        None
                    } else {
                        Some(child.compile())
                    };
                    queries.push((occur, query));
                }
                if !deferred.is_empty() {
                    let mut filters: Vec<_> = outer_filters
                        .iter()
                        .map(|query| query.box_clone())
                        .collect();
                    // Keep required predicates here for scoring and copy them into join inputs.
                    filters.extend(
                        queries
                            .iter()
                            .filter(|(occur, _)| *occur == Occur::Must)
                            .filter_map(|(_, query)| query.as_ref())
                            .map(|query| query.box_clone()),
                    );
                    for (index, child) in deferred {
                        queries[index].1 = Some(child.compile_with_filters(&filters));
                    }
                }
                let mut queries: Vec<_> = queries
                    .into_iter()
                    .map(|(occur, query)| (occur, query.expect("all clauses have been converted")))
                    .collect();
                if queries.iter().all(|(occur, _)| *occur == Occur::MustNot) {
                    queries.push((
                        Occur::Must,
                        Box::new(ConstScoreQuery::new(Box::new(AllQuery), 0.0)),
                    ));
                }
                Box::new(BooleanQuery::new(queries))
            }
            Some(Self::Omitted) => unreachable!("omitted node was trimmed"),
        }
    }
}

impl QueryParser {
    pub fn new(schema: Schema, default_fields: Vec<Field>, tokenizers: TokenizerManager) -> Self {
        Self {
            ordinary: tantivy::query::QueryParser::new(
                schema.clone(),
                default_fields,
                tokenizers.clone(),
            ),
            tokenizers,
            families: Default::default(),
            scope_filter: None,
            schema,
            conjunction_by_default: false,
        }
    }

    pub fn for_index(index: &Index, default_fields: Vec<Field>) -> Self {
        Self::new(index.schema(), default_fields, index.tokenizers().clone())
    }

    pub fn set_conjunction_by_default(&mut self) {
        self.conjunction_by_default = true;
    }

    pub fn set_field_boost(&mut self, field: Field, boost: Score) {
        self.ordinary.set_field_boost(field, boost);
    }

    pub fn set_field_fuzzy(&mut self, field: Field, prefix: bool, distance: u8, transpose: bool) {
        self.ordinary
            .set_field_fuzzy(field, prefix, distance, transpose);
    }

    pub fn allow_regexes(&mut self) {
        self.ordinary.allow_regexes();
    }

    /// Register the stored alias field as a language binder. Posting fields
    /// and analyzer names are explicit, never guessed from the field name.
    pub fn register_fuzzy(
        &mut self,
        fields: fuzzy::Fields,
        max_candidates: usize,
    ) -> Result<(), QueryParserError> {
        let invalid = |why: &str| {
            QueryParserError::UnsupportedQuery(format!("invalid $fuzzy registration: {why}"))
        };
        if max_candidates == 0 {
            return Err(invalid("candidate bound must be positive"));
        }
        for (field, tokenizer) in [
            (fields.canonical, Some(fuzzy::NAME_TOKENIZER)),
            (fields.folded, Some(fuzzy::FOLDED_NAME_TOKENIZER)),
            (fields.stored, None),
            (fields.identity, None),
        ] {
            let entry = self
                .schema
                .fields()
                .find(|(f, _)| *f == field)
                .map(|(_, e)| e)
                .ok_or_else(|| invalid("unknown field"))?;
            let FieldType::Str(options) = entry.field_type() else {
                return Err(invalid("fields must be text"));
            };
            if let Some(name) = tokenizer {
                if options.get_indexing_options().map(|o| o.tokenizer()) != Some(name)
                    || self.tokenizers.get(name).is_none()
                {
                    return Err(invalid("posting tokenizer missing or incompatible"));
                }
            } else if !entry.is_stored() {
                return Err(invalid("aliases and identity must be stored"));
            }
        }
        self.families
            .insert(fields.stored, (fields, max_candidates));
        Ok(())
    }

    /// Restrict every document scope independently, without modifying the
    /// syntax or rescuing an invalid/empty user root. Use an exact filter.
    pub fn set_scope_filter(&mut self, filter: Box<dyn Query>) {
        self.scope_filter = Some(filter);
    }

    pub fn parse_plan(&self, text: &str) -> Result<QueryPlan, QueryParserError> {
        let ast = query_grammar::parse_query(text).map_err(|_| {
            // Preserve nested call diagnostics without executing a recovered AST.
            let (ast, errors) = query_grammar::parse_query_lenient(text);
            let message = if ast.has_extension() {
                errors
                    .first()
                    .map(|e| format!("{} at position {}", e.message, e.pos))
            } else {
                None
            };
            QueryParserError::SyntaxError(message.unwrap_or_else(|| text.to_owned()))
        })?;
        self.plan(ast, true)
    }

    pub fn build_plan_from_user_input_ast(
        &self,
        ast: UserInputAst,
    ) -> Result<QueryPlan, QueryParserError> {
        self.plan(ast, false)
    }

    fn plan(&self, ast: UserInputAst, simplify: bool) -> Result<QueryPlan, QueryParserError> {
        let (scope, errors) = self.resolve_root(ast, "root");
        first_error(errors)?;
        Ok(scope.compile(simplify))
    }

    pub fn parse_query(&self, text: &str) -> Result<Box<dyn Query>, QueryParserError> {
        Ok(self.parse_plan(text)?.into_query())
    }

    pub fn parse_query_lenient(&self, text: &str) -> (Box<dyn Query>, Vec<QueryParserError>) {
        let (ast, diagnostics) = query_grammar::parse_query_lenient(text);
        let errors = diagnostics
            .into_iter()
            .map(|e| QueryParserError::SyntaxError(format!("{} at position {}", e.message, e.pos)))
            .collect();
        self.lenient(ast, errors)
    }

    pub fn build_query_from_user_input_ast(
        &self,
        ast: UserInputAst,
    ) -> Result<Box<dyn Query>, QueryParserError> {
        Ok(self.build_plan_from_user_input_ast(ast)?.into_query())
    }

    pub fn build_query_from_user_input_ast_lenient(
        &self,
        ast: UserInputAst,
    ) -> (Box<dyn Query>, Vec<QueryParserError>) {
        self.lenient(ast, Vec::new())
    }

    fn lenient(
        &self,
        ast: UserInputAst,
        mut errors: Vec<QueryParserError>,
    ) -> (Box<dyn Query>, Vec<QueryParserError>) {
        // Ordinary Tantivy recovery is retained; extensions may never widen
        // a negative join or conjunction by dropping an invalid operand.
        let fail_closed = ast.has_extension() || self.scope_filter.is_some();
        if fail_closed && !errors.is_empty() {
            return (Box::new(EmptyQuery), errors);
        }
        let (scope, diagnostics) = self.resolve_root(ast, "root");
        errors.extend(diagnostics);
        if fail_closed && !errors.is_empty() {
            return (Box::new(EmptyQuery), errors);
        }
        (scope.compile(false).into_query(), errors)
    }

    fn resolve_root(&self, mut ast: UserInputAst, path: &str) -> (Scope, Vec<QueryParserError>) {
        let mut fuzzy = None;
        let mut errors = Vec::new();
        if ast.has_local_fuzzy() {
            if let Err(error) = self.extract_fuzzy(&mut ast, &mut fuzzy, path) {
                errors.push(error);
                ast = UserInputAst::empty_query();
            }
        }
        let (mut node, diagnostics) = self.resolve(ast, path);
        errors.extend(diagnostics);
        if !matches!(node, Node::Omitted) && node.all_negative() {
            errors.push(QueryParserError::AllButQueryForbidden);
            node.make_non_negative();
        }
        let filter = self.scope_filter.as_ref().map(|q| q.box_clone());
        (
            Scope {
                node,
                fuzzy,
                filter,
            },
            errors,
        )
    }

    // On a required-only path E[P/F] = E[All/F] AND P. Extracting the
    // operation at the scope boundary keeps P out of compile_with_filters
    // and prevents the cap from running on the wrong side of a join.
    fn extract_fuzzy(
        &self,
        ast: &mut UserInputAst,
        found: &mut Option<fuzzy::Prepared>,
        path: &str,
    ) -> Result<(), QueryParserError> {
        let unsupported =
            |why: &str| QueryParserError::UnsupportedQuery(format!("{path}.$fuzzy: {why}"));
        match ast {
            UserInputAst::Clause(children) => {
                let default = if self.conjunction_by_default {
                    query_grammar::Occur::Must
                } else {
                    query_grammar::Occur::Should
                };
                for (occur, child) in children {
                    let occur = occur.unwrap_or(default);
                    if occur == query_grammar::Occur::Should {
                        return Err(unsupported(
                            "optional clauses are unsupported here; use AND or +",
                        ));
                    }
                    if child.has_local_fuzzy() {
                        if occur != query_grammar::Occur::Must {
                            return Err(unsupported("must be positive, not prohibited or negated"));
                        }
                        self.extract_fuzzy(child, found, path)?;
                    }
                }
            }
            UserInputAst::Boost(_, _) => return Err(unsupported("boosts are not supported")),
            UserInputAst::Leaf(leaf) => {
                let UserInputLeaf::Fuzzy { field, text } = &**leaf else {
                    unreachable!()
                };
                if found.is_some() {
                    return Err(unsupported("only one call is allowed per document scope"));
                }
                let name = field
                    .as_ref()
                    .ok_or_else(|| unsupported("requires an explicit registered label field"))?;
                let (fields, bound) = self
                    .schema
                    .get_field(name)
                    .ok()
                    .and_then(|f| self.families.get(&f))
                    .ok_or_else(|| unsupported(&format!("unregistered label field '{name}'")))?;
                *found = Some(
                    fuzzy::Prepared::new(
                        &self.tokenizers,
                        *fields,
                        text,
                        *bound,
                        format!("{path}.{name}:$fuzzy"),
                    )
                    .map_err(|e| unsupported(&e.to_string()))?,
                );
                **leaf = UserInputLeaf::All;
            }
        }
        Ok(())
    }

    fn resolve(&self, ast: UserInputAst, path: &str) -> (Node, Vec<QueryParserError>) {
        match ast {
            UserInputAst::Clause(children) if children.is_empty() => {
                (Node::Query(Box::new(EmptyQuery)), Vec::new())
            }
            UserInputAst::Clause(children) => {
                let default = if self.conjunction_by_default {
                    Occur::Must
                } else {
                    Occur::Should
                };
                let mut nodes = Vec::with_capacity(children.len());
                let mut errors = Vec::new();
                for (i, (occur, child)) in children.into_iter().enumerate() {
                    let (node, mut child_errors) = self.resolve(child, &format!("{path}[{i}]"));
                    nodes.push((occur.map(translate_occur).unwrap_or(default), node));
                    errors.append(&mut child_errors);
                }
                (Node::Clause(nodes), errors)
            }
            UserInputAst::Boost(child, boost) => {
                let (node, errors) = self.resolve(*child, path);
                let boost = boost.into_inner() as Score;
                let node = if (boost - 1.0).abs() < Score::EPSILON {
                    node
                } else {
                    Node::Boost(Box::new(node), boost)
                };
                (node, errors)
            }
            UserInputAst::Leaf(leaf) => self.resolve_leaf(*leaf, path),
        }
    }

    fn resolve_leaf(&self, leaf: UserInputLeaf, path: &str) -> (Node, Vec<QueryParserError>) {
        let leaf = match leaf {
            UserInputLeaf::InvalidExtension { message } => {
                return (
                    Node::Omitted,
                    vec![QueryParserError::UnsupportedQuery(format!(
                        "{path}: {message}"
                    ))],
                )
            }
            UserInputLeaf::Fuzzy { .. } => {
                return (
                    Node::Omitted,
                    vec![QueryParserError::UnsupportedQuery("unbound $fuzzy".into())],
                )
            }
            UserInputLeaf::Literal(value) => {
                ordinary::UserInputLeaf::Literal(ordinary::UserInputLiteral {
                    field_name: value.field_name,
                    phrase: value.phrase,
                    delimiter: match value.delimiter {
                        Delimiter::None => ordinary::Delimiter::None,
                        Delimiter::SingleQuotes => ordinary::Delimiter::SingleQuotes,
                        Delimiter::DoubleQuotes => ordinary::Delimiter::DoubleQuotes,
                    },
                    slop: value.slop,
                    prefix: value.prefix,
                })
            }
            UserInputLeaf::All => ordinary::UserInputLeaf::All,
            UserInputLeaf::Range {
                field,
                lower,
                upper,
            } => ordinary::UserInputLeaf::Range {
                field,
                lower: translate_bound(lower),
                upper: translate_bound(upper),
            },
            UserInputLeaf::Set { field, elements } => {
                ordinary::UserInputLeaf::Set { field, elements }
            }
            UserInputLeaf::Exists { field } => ordinary::UserInputLeaf::Exists { field },
            UserInputLeaf::RowExists { field, predicates } => {
                let rows = predicates
                    .into_iter()
                    .map(|(child, value)| RowPredicate::equal(child, value));
                return match ExistsPlan::resolve(&self.schema, &field, rows) {
                    Ok(plan) => (Node::Query(Box::new(plan)), Vec::new()),
                    Err(error) => (
                        Node::Omitted,
                        vec![QueryParserError::UnsupportedQuery(format!(
                            "{path}.{field}:$exists: {error}"
                        ))],
                    ),
                };
            }
            UserInputLeaf::Regex { field, pattern } => {
                ordinary::UserInputLeaf::Regex { field, pattern }
            }
            UserInputLeaf::Spatial {
                field,
                predicate,
                coordinates,
                inner_query,
            } => {
                return self
                    .resolve_spatial(
                        field,
                        predicate,
                        coordinates
                            .into_iter()
                            .map(|(lon, lat)| [lon.0, lat.0])
                            .collect(),
                        inner_query,
                        path,
                    )
                    .unwrap_or_else(|error| (Node::Omitted, vec![error]));
            }
        };
        self.ordinary_leaf(leaf)
    }

    fn ordinary_leaf(&self, leaf: ordinary::UserInputLeaf) -> (Node, Vec<QueryParserError>) {
        use ordinary::UserInputLeaf as Leaf;
        // Check the parsed path, not the raw query: values may contain
        // both separators. An embedded NUL would reach Tantivy's assertion
        // that a newly constructed JSON path has no value bytes yet.
        let name = match &leaf {
            Leaf::Literal(literal) => literal.field_name.as_deref(),
            Leaf::Range { field, .. } | Leaf::Set { field, .. } | Leaf::Regex { field, .. } => {
                field.as_deref()
            }
            Leaf::Exists { field } => Some(field.as_str()),
            Leaf::All => None,
        };
        let reserved = name.and_then(|name| {
            let code = crate::reserved_json_char(name)?;
            // A declared field name is not a JSON path. An unresolved
            // name can itself be the path of a default JSON field.
            match self.schema.find_field(name) {
                Some((_, path)) => crate::reserved_json_char(path),
                None => Some(code),
            }
        });
        if let Some(code) = reserved {
            return (
                Node::Omitted,
                vec![QueryParserError::UnsupportedQuery(format!(
                    "JSON path contains reserved {code}"
                ))],
            );
        }
        let (query, errors) = self
            .ordinary
            .build_query_from_user_input_ast_lenient(ordinary::UserInputAst::Leaf(Box::new(leaf)));
        // Only a single ordinary leaf has this omission contract. Empty sets remain
        // TermSetQuery operands; explicit empty ASTs never pass through this adapter.
        let node = if query.is::<EmptyQuery>() {
            Node::Omitted
        } else {
            Node::Query(query)
        };
        (node, errors)
    }

    fn resolve_spatial(
        &self,
        field: Option<String>,
        predicate: SpatialPredicateKind,
        coordinates: Vec<[f64; 2]>,
        inner: Option<Box<UserInputAst>>,
        scope_path: &str,
    ) -> Result<(Node, Vec<QueryParserError>), QueryParserError> {
        let path = field.ok_or_else(|| {
            QueryParserError::UnsupportedQuery(
                "Spatial query requires an explicit field name.".into(),
            )
        })?;
        let (field, json_path) = self
            .schema
            .find_field(&path)
            .ok_or_else(|| QueryParserError::FieldDoesNotExist(path.clone()))?;
        if !json_path.is_empty() {
            return Err(QueryParserError::UnsupportedQuery(
                "Spatial query does not support json paths.".into(),
            ));
        }
        if !matches!(self.schema.get_field_entry(field).field_type(), FieldType::Custom(options) if options.type_name() == "spatial")
        {
            return Err(QueryParserError::UnsupportedQuery(
                "Spatial predicates require a spatial field.".into(),
            ));
        }
        if inner.is_some() && !coordinates.is_empty() {
            return Err(QueryParserError::UnsupportedQuery(
                "Spatial joins cannot also specify coordinates.".into(),
            ));
        }
        let predicate = match predicate {
            SpatialPredicateKind::Intersects => SpatialPredicate::Intersects,
            SpatialPredicateKind::Contains => SpatialPredicate::Contains,
            SpatialPredicateKind::Covers => SpatialPredicate::Covers,
            SpatialPredicateKind::CoveredBy => SpatialPredicate::CoveredBy,
            SpatialPredicateKind::Within(radius) => SpatialPredicate::DistanceWithin(radius.0),
            SpatialPredicateKind::Between(_, _) => {
                return Err(QueryParserError::UnsupportedQuery(
                    "$between is not supported.".into(),
                ))
            }
            SpatialPredicateKind::Knn(_) => {
                return Err(QueryParserError::UnsupportedQuery(
                    "$knn is not supported.".into(),
                ))
            }
        };
        if let Some(inner) = inner {
            let (inner, errors) = self.resolve_root(*inner, &format!("{scope_path}.{path}.$query"));
            let relation = match predicate {
                SpatialPredicate::Intersects => SpatialRelation::Intersects,
                SpatialPredicate::Contains => SpatialRelation::Contains,
                SpatialPredicate::Covers => SpatialRelation::Covers,
                SpatialPredicate::CoveredBy => SpatialRelation::CoveredBy,
                SpatialPredicate::DistanceWithin(radius) => SpatialRelation::Near(radius),
            };
            return Ok((
                Node::Join {
                    field,
                    relation,
                    inner: Box::new(inner),
                },
                errors,
            ));
        }
        Ok((
            Node::Query(Box::new(SpatialQuery::with_predicate(
                field,
                coordinates,
                predicate,
            ))),
            Vec::new(),
        ))
    }
}

fn first_error(errors: Vec<QueryParserError>) -> Result<(), QueryParserError> {
    errors.into_iter().next().map_or(Ok(()), Err)
}

fn translate_occur(occur: query_grammar::Occur) -> Occur {
    match occur {
        query_grammar::Occur::Must => Occur::Must,
        query_grammar::Occur::Should => Occur::Should,
        query_grammar::Occur::MustNot => Occur::MustNot,
    }
}

fn translate_bound(bound: UserInputBound) -> ordinary::UserInputBound {
    match bound {
        UserInputBound::Unbounded => ordinary::UserInputBound::Unbounded,
        UserInputBound::Inclusive(value) => ordinary::UserInputBound::Inclusive(value),
        UserInputBound::Exclusive(value) => ordinary::UserInputBound::Exclusive(value),
    }
}

#[cfg(test)]
#[path = "parser_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "parser_structure_tests.rs"]
mod structure_tests;
