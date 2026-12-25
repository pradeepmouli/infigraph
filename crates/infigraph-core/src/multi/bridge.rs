use anyhow::Result;

use crate::graph::GraphBackend;

pub fn promote_bridges_to_calls(backend: &dyn GraphBackend) -> Result<usize> {
    let scope = backend.scope();
    let views = scope.bit();
    let in_view_bridge = scope.holds_all(&["a", "b"]);
    let in_view_call = scope.holds_all(&["a", "r"]);
    let in_view_ends = scope.holds_all(&["a", "b"]);
    let query = format!(
        "MATCH (a:Symbol)-[b:BRIDGE_TO]->(t:Symbol) WHERE {in_view_bridge} \
         RETURN a.id, t.id, b.bridge_kind"
    );
    let bridges = backend.raw_query(&query)?;

    let mut promoted = 0;
    for row in &bridges {
        if row.len() < 2 {
            continue;
        }
        let source_id = &row[0];
        let target_id = &row[1];

        let check = format!(
            "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE {} AND {} AND {in_view_call} RETURN a.id",
            scope.id_is_for("Symbol", "a", source_id),
            scope.id_is_for("Symbol", "b", target_id),
        );
        let existing = backend.raw_query(&check).unwrap_or_default();
        if !existing.is_empty() {
            continue;
        }

        let insert = format!(
            "MATCH (a:Symbol), (b:Symbol) WHERE {} AND {} AND {in_view_ends} CREATE (a)-[:CALLS {{views: {views}}}]->(b)",
            scope.id_is_for("Symbol", "a", source_id),
            scope.id_is_for("Symbol", "b", target_id),
        );
        if backend.raw_query(&insert).is_ok() {
            promoted += 1;
        }
    }
    Ok(promoted)
}
