use std::sync::Arc;

use raddle::RaddlePlugin;
use tantivy::schema::Schema;
use tantivy::SegmentPlugin;

/// The combined fixtures have one application declaration. Vary only its order.
pub fn combined(
    raddle_first: bool,
) -> impl Fn(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
    move |schema| {
        let mut plugins = vec![
            riffle::spatial_plugin(),
            Arc::new(RaddlePlugin::new(schema)?),
        ];
        if raddle_first {
            plugins.reverse();
        }
        Ok(plugins)
    }
}
