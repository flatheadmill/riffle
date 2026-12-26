#[cfg(feature = "distance-sport")]
pub mod sport;
mod parser;
mod spatial;

pub use parser::{QueryParser, QueryPlan};
pub use spatial::{SpatialPredicate, SpatialQuery};
pub use tantivy::query::QueryParserError;

mod executor;
pub use executor::{PlanNode, SegmentResult, SpatialExecutor, SpatialRelation, StageOutput};

#[cfg(test)]
mod parser_integration_tests;
