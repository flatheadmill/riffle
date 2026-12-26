# Riffle Query Grammar

This crate parses Riffle queries into a recursive AST. It derives from
Tantivy query-grammar at commit `14cde3289`. The original MIT notice and
author list are retained in this crate.

Spatial joins accept a query argument, for example
`geometry:$within(1km, $query(kind:trail AND open:true))`. The `inner_query`
field of `UserInputLeaf::Spatial` contains `Option<Box<UserInputAst>>`.
Callers can inspect and modify that child before building an executable query.
It is serialized as a nested AST object; earlier versions stored query text.
Literal geometry has `inner_query: None`, serialized as `null`.

Both parser entry points parse query arguments recursively. Spatial calls
retain their legacy allowance for whitespace before the opening parenthesis.
New operators reserve an adjacent unquoted call at a term position; quoted
literals and regexes retain their own rules. A line break can separate
`AND` or `OR` from its operand.

`label:$fuzzy("Riversdie Park")` produces a `UserInputLeaf::Fuzzy`. Only
the engine can bind the explicit field to a registered label family.
Rewriting retains local fuzzy occurrences and their boosts for validation;
field groups cannot supply or shadow a fuzzy field. Unknown and malformed
calls fail strictly. Lenient syntax recovery on an extension returns
diagnostics and a non-executable `InvalidExtension` marker rather than
dropping the call and widening the surviving query.

`tags:$exists(key:amenity AND value:school)` produces one
`UserInputLeaf::RowExists` with an ordered list of string equalities, not
a Boolean subtree. A field group cannot supply or override the group name.
Rewriting preserves separate calls even when identical. Tantivy's `field:*`
still produces the distinct `UserInputLeaf::Exists` leaf.

The grammar recognizes spatial syntax independently of execution support.
The query engine decides which predicates are supported by each surface.

Rewriting descends through boosts and nested spatial queries. Repeated
clauses inside a boosted group are deduplicated. This preserves the
extended grammar's behavior and intentionally differs from Tantivy's
ordinary grammar, whose rewrite does not descend through boosts.
