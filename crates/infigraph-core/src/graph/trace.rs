//! Walking the call graph to a depth, and the text every front end prints for
//! it. MCP and the CLI share these, so a symbol is named by its id in both.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;

use super::{GraphBackend, ImpactRow};

/// Deepest walk a caller may ask for (the graph engine's own recursion bound).
pub const MAX_DEPTH: u32 = 30;
/// A caller/callee walk stops after naming this many symbols: every one costs
/// a query, and a longer list is not read.
pub const MAX_FOUND: usize = 500;

/// Symbols found by a walk, each with the fewest hops that reach it.
pub struct Walk {
    pub found: Vec<(String, u32)>,
    pub truncated: bool,
}

/// Breadth-first from `starts`, `step` giving a symbol's direct neighbours.
/// A start is reported too when the walk leads back to it (recursion, or one
/// sibling method calling another), as a direct query reports it.
pub fn walk(
    starts: &[String],
    depth: u32,
    mut step: impl FnMut(&str) -> Result<Vec<String>>,
) -> Result<Walk> {
    let mut expanded: HashSet<String> = starts.iter().cloned().collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = starts.to_vec();
    let mut found = Vec::new();
    for hop in 1..=depth.clamp(1, MAX_DEPTH) {
        let mut level = BTreeSet::new();
        for id in &frontier {
            level.extend(step(id)?.into_iter().filter(|n| !seen.contains(n)));
        }
        frontier = Vec::new();
        for id in level {
            if found.len() == MAX_FOUND {
                return Ok(Walk {
                    found,
                    truncated: true,
                });
            }
            seen.insert(id.clone());
            if expanded.insert(id.clone()) {
                frontier.push(id.clone());
            }
            found.push((id, hop));
        }
        if frontier.is_empty() {
            break;
        }
    }
    Ok(Walk {
        found,
        truncated: false,
    })
}

/// One symbol id per line; with a depth above 1, each says its distance.
pub fn render_walk(walk: &Walk, depth: u32) -> String {
    let mut lines: Vec<String> = walk
        .found
        .iter()
        .map(|(id, hop)| match depth {
            0 | 1 => id.clone(),
            _ => format!("{id}  (hop {hop})"),
        })
        .collect();
    if walk.truncated {
        lines.push(format!(
            "(stopped at {MAX_FOUND} symbols; lower `depth` or use transitive_impact)"
        ));
    }
    lines.join("\n")
}

/// Everything that depends on any of `ids` within `depth` hops, nearest first.
pub fn impact(
    backend: &dyn GraphBackend,
    ids: &[String],
    depth: u32,
) -> Result<Vec<(ImpactRow, u32)>> {
    let mut hops: HashMap<String, (ImpactRow, u32)> = HashMap::new();
    for id in ids {
        let mut reached = 0;
        for hop in 1..=depth.min(MAX_DEPTH) {
            let rows = backend.transitive_impact(id, hop)?;
            // Each depth holds the ones before it: no growth means no deeper.
            if rows.len() == reached {
                break;
            }
            reached = rows.len();
            for row in rows {
                let entry = hops.entry(row.id.clone()).or_insert((row, hop));
                entry.1 = entry.1.min(hop);
            }
        }
    }
    let mut out: Vec<(ImpactRow, u32)> = hops.into_values().collect();
    out.sort_by(|a, b| (a.1, &a.0.id).cmp(&(b.1, &b.0.id)));
    Ok(out)
}

pub fn render_impact(rows: &[(ImpactRow, u32)]) -> String {
    rows.iter()
        .map(|(row, hop)| format!("{}  ({}, hop {hop})", row.id, row.kind))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(edges: &[(&str, &str)]) -> impl FnMut(&str) -> Result<Vec<String>> {
        let edges: Vec<(String, String)> = edges
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        move |id| {
            Ok(edges
                .iter()
                .filter(|(from, _)| from == id)
                .map(|(_, to)| to.clone())
                .collect())
        }
    }

    #[test]
    fn a_symbol_is_listed_once_at_its_shortest_distance() {
        let walk = walk(
            &["a".into()],
            3,
            step(&[("a", "b"), ("a", "c"), ("b", "c"), ("c", "d")]),
        )
        .unwrap();
        assert_eq!(render_walk(&walk, 3), "b  (hop 1)\nc  (hop 1)\nd  (hop 2)");
    }

    #[test]
    fn a_cycle_ends_and_names_the_start_it_leads_back_to() {
        let walk = walk(&["a".into()], 10, step(&[("a", "b"), ("b", "a")])).unwrap();
        assert_eq!(render_walk(&walk, 10), "b  (hop 1)\na  (hop 2)");
    }

    #[test]
    fn a_long_walk_stops_and_says_so() {
        let walk = walk(&["a".into()], 2, |_| {
            Ok((0..=MAX_FOUND).map(|i| format!("s{i:04}")).collect())
        })
        .unwrap();
        assert!(walk.truncated);
        assert_eq!(walk.found.len(), MAX_FOUND);
    }
}
