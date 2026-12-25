//! What a SCIP import put on a file's symbols, carried over a write of that
//! file, symbol by symbol.
//!
//! A write replaces every row of a file, whatever part of it changed. The rows
//! it puts back come from tree-sitter alone, so without this one edited
//! function costs its whole file the monikers, the docs, the symbols only SCIP
//! knows (parameters, locals, fields) and every edge the import resolved.
//!
//! A symbol is *unchanged* when the write has the same id with the same body
//! hash, kind, parameters, return type and number of lines.
//!
//! * An unchanged symbol keeps all of it. A SCIP-only symbol goes with the
//!   nearest symbol its id names as an owner, on the line that owner moved to;
//!   one with no owner in the file is not kept, since nothing says whether it
//!   is still there.
//! * A changed symbol keeps an outgoing edge only when its new text still
//!   names the target the same way: a call that was removed must not live on.
//!   `REFERENCES` has no tree-sitter counterpart to check against, so it goes.
//!   It also loses its moniker, and that is what makes the loss visible:
//!   `GraphQuery::scip_inputs` counts monikers, so the indexer is behind even
//!   after the edit is taken back (`scip::freshness`).
//!
//! Edges *into* these symbols are `IncomingEdges`' (store_util.rs). Restore
//! this first: some of them end at a SCIP-only symbol.
//!
//! One thing it cannot see: an unchanged body whose names now mean something
//! else (an import line switched to another module that has the same name). The
//! old edge stays beside the one the resolver adds.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;

use super::gated::GatedConnection;
use super::scope::Scope;
use super::store_util::{
    escape, literal_round_trip, pair_edge_statement, pair_literals, raw_string,
};
use crate::model::{FileExtraction, RelationKind, Symbol};

/// The tables a SCIP import writes (`scip::metadata::reference_tables` and
/// `implementation_table`). TESTED_BY is derived from the others.
const SCIP_EDGE_TABLES: &[&str] = &[
    "CALLS",
    "INHERITS",
    "IMPLEMENTS",
    "READS",
    "WRITES",
    "REFERENCES",
];

/// Rows and edges per write statement.
const ROWS_PER_WRITE: usize = 500;
const EDGES_PER_WRITE: usize = 2000;

const COLUMNS: &str = "s.id, s.name, s.kind, s.file, s.language, s.visibility, s.parent, \
     s.docstring, s.parameters, s.return_type, s.signature_hash, s.scip_id, \
     s.start_line, s.end_line";

/// A symbol's row as the graph holds it before the write.
#[derive(Clone)]
struct Stored {
    id: String,
    name: String,
    kind: String,
    file: String,
    language: String,
    visibility: String,
    parent: String,
    docstring: String,
    parameters: String,
    return_type: String,
    signature_hash: String,
    scip_id: String,
    start: i64,
    end: i64,
}

impl Stored {
    fn from_row(row: &[kuzu::Value]) -> Option<Self> {
        let text = |i: usize| row.get(i).map(|v| raw_string(v).to_string());
        let line = |i: usize| row.get(i)?.to_string().parse::<i64>().ok();
        Some(Self {
            id: text(0)?,
            name: text(1)?,
            kind: text(2)?,
            file: text(3)?,
            language: text(4)?,
            visibility: text(5)?,
            parent: text(6)?,
            docstring: text(7)?,
            parameters: text(8)?,
            return_type: text(9)?,
            signature_hash: text(10)?,
            scip_id: text(11)?,
            start: line(12)?,
            end: line(13)?,
        })
    }

    fn is_unchanged(&self, new: &Symbol) -> bool {
        let same = |stored: &str, new: Option<&str>| {
            literal_round_trip(stored) == literal_round_trip(new.unwrap_or(""))
        };
        self.signature_hash == new.signature_hash
            && self.kind == new.kind.as_str()
            && same(&self.parameters, new.parameters.as_deref())
            && same(&self.return_type, new.return_type.as_deref())
            && self.end - self.start
                == i64::from(new.span.end_line) - i64::from(new.span.start_line)
    }
}

/// What a kept symbol gets back on the row tree-sitter wrote.
struct Attributes {
    id: String,
    scip_id: String,
    /// `None` leaves the written one.
    docstring: Option<String>,
    /// Parent and visibility, which an import sets for a local symbol alone.
    scope: Option<(String, String)>,
}

#[derive(Default)]
pub(crate) struct ScipCarry {
    attributes: Vec<Attributes>,
    symbols: Vec<Stored>,
    /// By table. None of them is one the write itself makes.
    edges: BTreeMap<String, Vec<(String, String)>>,
    scope: Option<Scope>,
}

impl ScipCarry {
    /// Reads what `extractions` leaves standing. Call before the old rows are
    /// deleted.
    pub(crate) fn capture(
        conn: &GatedConnection<'_>,
        extractions: &[FileExtraction],
        scope: Scope,
    ) -> Result<Self> {
        let list = |files: &mut dyn Iterator<Item = &str>| -> String {
            files
                .map(|f| format!("'{}'", escape(f)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let (in_view, in_view_edge) = (scope.holds("s"), scope.holds_all(&["a", "r", "b"]));
        let mut stored: Vec<Stored> = conn
            .query(&format!(
                "MATCH (s:Symbol) WHERE s.file IN [{}] AND {in_view} RETURN {COLUMNS}",
                list(&mut extractions.iter().map(|e| e.file.as_str()))
            ))
            .map_err(|e| anyhow::anyhow!("reading the SCIP data of the replaced symbols: {e}"))?
            .filter_map(|row| Stored::from_row(&row))
            .collect();
        // A file no import touched has nothing to carry: its rows are written
        // as before.
        let enriched: HashSet<String> = stored
            .iter()
            .filter(|s| !s.scip_id.is_empty())
            .map(|s| s.file.clone())
            .collect();
        if enriched.is_empty() {
            return Ok(Self::default());
        }
        stored.retain(|s| enriched.contains(&s.file));

        let new: HashMap<&str, &Symbol> = extractions
            .iter()
            .flat_map(|e| e.symbols.iter().map(|s| (s.id.as_str(), s)))
            .collect();
        // Unchanged symbols by id, with their lines before and how far they moved.
        let unchanged: HashMap<&str, (i64, i64, i64)> = stored
            .iter()
            .filter_map(|s| {
                let now = new.get(s.id.as_str()).filter(|now| s.is_unchanged(now))?;
                let moved = i64::from(now.span.start_line) - s.start;
                Some((s.id.as_str(), (s.start, s.end, moved)))
            })
            .collect();

        let mut carry = Self {
            scope: Some(scope),
            ..Self::default()
        };
        for s in &stored {
            match new.get(s.id.as_str()) {
                Some(now) => {
                    if unchanged.contains_key(s.id.as_str()) {
                        carry.attributes.extend(attributes_of(s, now));
                    }
                }
                None if !s.scip_id.is_empty() => {
                    let owner = owner_of(&s.id, &new).and_then(|id| unchanged.get(id));
                    // The id of a parameter names its function, not which
                    // overload of it; the line does.
                    if let Some((start, end, moved)) = owner {
                        if (*start..=*end).contains(&s.start) {
                            let mut kept = s.clone();
                            kept.start += moved;
                            kept.end += moved;
                            carry.symbols.push(kept);
                        }
                    }
                }
                None => {}
            }
        }

        let whole: HashSet<&str> = unchanged
            .keys()
            .copied()
            .chain(carry.symbols.iter().map(|s| s.id.as_str()))
            .collect();
        let text = NewEdges::of(extractions, &new);
        // One statement for all the tables: each costs a scan of its own.
        let rows = conn
            .query(&format!(
                "MATCH (a:Symbol)-[r:{}]->(b:Symbol) WHERE a.file IN [{}] AND {in_view_edge} \
                 RETURN DISTINCT label(r), a.id, b.id",
                SCIP_EDGE_TABLES.join("|"),
                list(&mut enriched.iter().map(String::as_str))
            ))
            .map_err(|e| anyhow::anyhow!("reading the edges out of the replaced symbols: {e}"))?;
        for row in rows.filter(|row| row.len() >= 3) {
            let (table, from, to) = (
                raw_string(&row[0]),
                raw_string(&row[1]),
                raw_string(&row[2]),
            );
            let stands = whole.contains(from) || text.names(table, from, to);
            if stands && !text.writes(table, from, to) {
                let pair = (from.to_string(), to.to_string());
                carry.edges.entry(table.to_string()).or_default().push(pair);
            }
        }
        Ok(carry)
    }

    /// Puts it back. Call after the new rows are written.
    pub(crate) fn restore(&self, conn: &GatedConnection<'_>) -> Result<()> {
        let Some(scope) = self.scope else {
            return Ok(());
        };
        // On a store of several views a file's new version may be one the view reached:
        // rows another view wrote, and holds. Those stand as they are, with whatever an
        // import put on them. What is carried goes only on rows that are this view's
        // alone, which is every row of a version it has just inserted.
        let several_views = conn.store().several_views(conn)?;
        let reached: HashSet<String> = if several_views && !self.symbols.is_empty() {
            let files: HashSet<&str> = self.symbols.iter().map(|s| s.file.as_str()).collect();
            let list: Vec<String> = files.iter().map(|f| format!("'{}'", escape(f))).collect();
            conn.query(&format!(
                "MATCH (m:Module) WHERE m.file IN [{}] AND {} AND m.views <> {} RETURN m.file",
                list.join(", "),
                scope.holds("m"),
                scope.bit()
            ))
            .map_err(|e| anyhow::anyhow!("reading which versions other views hold: {e}"))?
            .filter_map(|row| row.first().map(|v| raw_string(v).to_string()))
            .collect()
        } else {
            HashSet::new()
        };
        let own_rows_only = if several_views {
            format!(" AND s.views = {}", scope.bit())
        } else {
            String::new()
        };
        for chunk in self.attributes.chunks(ROWS_PER_WRITE) {
            write_attributes(conn, chunk, scope, &own_rows_only)?;
        }
        let symbols: Vec<&Stored> = self
            .symbols
            .iter()
            .filter(|s| !reached.contains(&s.file))
            .collect();
        for chunk in symbols.chunks(ROWS_PER_WRITE) {
            let rows: Vec<String> = chunk.iter().map(|s| symbol_literal(s, scope)).collect();
            conn.query(&format!(
                "UNWIND [{}] AS s CREATE (:Symbol {{{}id: s.id, name: s.name, kind: s.kind, \
                 file: s.file, start_line: s.sl, end_line: s.el, signature_hash: s.hash, \
                 language: s.lang, visibility: s.vis, parent: s.parent, docstring: s.doc, \
                 complexity: 0, parameters: s.params, return_type: s.ret, scip_id: s.scip, \
                 views: {}}})",
                rows.join(", "),
                scope.key_from("s"),
                scope.bit()
            ))
            .map_err(|e| anyhow::anyhow!("putting the SCIP symbols back: {e}"))?;
        }
        for (table, pairs) in &self.edges {
            if several_views {
                // The symbols may be rows another view wrote, with these edges on them:
                // the view takes the ones that are there and writes the rest.
                super::store_util::write_absent_edges(
                    conn, "Symbol", "Symbol", table, pairs, scope,
                )
                .map_err(|e| anyhow::anyhow!("putting the {table} edges back: {e}"))?;
                continue;
            }
            // No look at what is there first: these start at symbols written a
            // moment ago, and `NewEdges::writes` left out what came with them.
            for chunk in pairs.chunks(EDGES_PER_WRITE) {
                conn.query(&pair_edge_statement(
                    "Symbol",
                    "Symbol",
                    table,
                    &pair_literals("Symbol", "Symbol", chunk, scope),
                    scope,
                ))
                .map_err(|e| anyhow::anyhow!("putting the {table} edges back: {e}"))?;
            }
        }
        Ok(())
    }
}

fn attributes_of(stored: &Stored, now: &Symbol) -> Option<Attributes> {
    if stored.scip_id.is_empty() {
        return None;
    }
    let written = words(now.docstring.as_deref().unwrap_or(""));
    let docstring = if stored.docstring.is_empty() {
        None
    } else if words(&stored.docstring).contains(&written) {
        Some(stored.docstring.clone())
    } else {
        // The comment above it was edited. The new one stands, without the
        // moniker: the indexer has to see it.
        return None;
    };
    Some(Attributes {
        id: stored.id.clone(),
        scip_id: stored.scip_id.clone(),
        docstring,
        scope: stored
            .scip_id
            .starts_with("local ")
            .then(|| (stored.parent.clone(), stored.visibility.clone())),
    })
}

/// A doc comment without its markup, which differs between tree-sitter's text
/// (`/// `, ` * `) and an indexer's.
fn words(doc: &str) -> String {
    doc.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The nearest symbol of `new` that `id` is spelled under.
fn owner_of<'a>(id: &'a str, new: &HashMap<&str, &Symbol>) -> Option<&'a str> {
    let mut rest = id;
    while let Some((head, _)) = rest.rsplit_once("::") {
        if new.contains_key(head) {
            return Some(head);
        }
        rest = head;
    }
    None
}

/// The last name of an id, without the ordinal of a repeated one (`f#2`).
fn last_name(id: &str) -> &str {
    let name = id.rsplit("::").next().unwrap_or(id);
    match name.rsplit_once('#') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => name,
    }
}

/// `INHERITS` and `IMPLEMENTS` are one group: tree-sitter and an indexer often
/// disagree on which of the two a heritage clause is.
fn relation_group(table: &'static str) -> &'static str {
    match table {
        "IMPLEMENTS" => "INHERITS",
        other => other,
    }
}

/// The relations of the new text.
struct NewEdges<'a> {
    /// `(relation group, source id, name of the target)`.
    named: HashSet<(&'static str, &'a str, &'a str)>,
    /// `(table, source id, target id)` of those the write makes an edge of: a
    /// target tree-sitter spells is one of the same file.
    written: HashSet<(&'static str, String, String)>,
}

impl<'a> NewEdges<'a> {
    fn of(extractions: &'a [FileExtraction], new: &HashMap<&str, &Symbol>) -> Self {
        let mut found = Self {
            named: HashSet::new(),
            written: HashSet::new(),
        };
        for r in extractions.iter().flat_map(|e| &e.relations) {
            let table = match r.kind {
                RelationKind::Calls | RelationKind::CalledBy => "CALLS",
                RelationKind::Inherits | RelationKind::InheritedBy => "INHERITS",
                RelationKind::Implements | RelationKind::ImplementedBy => "IMPLEMENTS",
                RelationKind::Reads => "READS",
                RelationKind::Writes => "WRITES",
                _ => continue,
            };
            let source = r.source_id.as_str();
            let name = last_name(&r.target_id);
            found.named.insert((relation_group(table), source, name));
            if new.contains_key(r.target_id.as_str()) {
                // As stored: a literal folds the control whitespace of an id.
                let (from, to) = (literal_round_trip(source), literal_round_trip(&r.target_id));
                found.written.insert((table, from, to));
            }
        }
        found
    }

    fn names(&self, table: &str, from: &str, to: &str) -> bool {
        SCIP_EDGE_TABLES
            .iter()
            .find(|t| **t == table)
            .is_some_and(|t| {
                self.named
                    .contains(&(relation_group(t), from, last_name(to)))
            })
    }

    fn writes(&self, table: &str, from: &str, to: &str) -> bool {
        SCIP_EDGE_TABLES
            .iter()
            .find(|t| **t == table)
            .is_some_and(|t| {
                self.written
                    .contains(&(*t, literal_round_trip(from), literal_round_trip(to)))
            })
    }
}

/// `only` narrows the rows written, as ` AND ...` after the view's own filter.
fn write_attributes(
    conn: &GatedConnection<'_>,
    rows: &[Attributes],
    scope: Scope,
    only: &str,
) -> Result<()> {
    let in_view = format!("{}{only}", scope.holds("s"));
    // A row names its symbol by key (`e.id` holds the key on a graph that has them).
    let key = scope.key_col_for("Symbol");
    let set = |assignments: &str, rows: Vec<String>| -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        conn.query(&format!(
            "UNWIND [{}] AS e MATCH (s:Symbol) WHERE s.{key} = e.id AND {in_view} SET {assignments}",
            rows.join(", ")
        ))
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("putting the SCIP data of kept symbols back: {e}"))
    };
    set(
        "s.scip_id = e.scip",
        rows.iter()
            .map(|a| {
                format!(
                    "{{id: {}, scip: '{}'}}",
                    scope.key_lit_for("Symbol", &a.id),
                    escape(&a.scip_id)
                )
            })
            .collect(),
    )?;
    set(
        "s.docstring = e.doc",
        rows.iter()
            .filter_map(|a| {
                let doc = a.docstring.as_deref()?;
                Some(format!(
                    "{{id: {}, doc: '{}'}}",
                    scope.key_lit_for("Symbol", &a.id),
                    escape(doc)
                ))
            })
            .collect(),
    )?;
    set(
        "s.parent = e.parent, s.visibility = e.vis",
        rows.iter()
            .filter_map(|a| {
                let (parent, visibility) = a.scope.as_ref()?;
                Some(format!(
                    "{{id: {}, parent: '{}', vis: '{}'}}",
                    scope.key_lit_for("Symbol", &a.id),
                    escape(parent),
                    escape(visibility)
                ))
            })
            .collect(),
    )
}

fn symbol_literal(s: &Stored, scope: Scope) -> String {
    format!(
        "{{{}id: '{}', name: '{}', kind: '{}', file: '{}', sl: {}, el: {}, hash: '{}', lang: '{}', \
         vis: '{}', parent: '{}', doc: '{}', params: '{}', ret: '{}', scip: '{}'}}",
        scope.key_field_for("Symbol", &s.id),
        escape(&s.id),
        escape(&s.name),
        escape(&s.kind),
        escape(&s.file),
        s.start,
        s.end,
        escape(&s.signature_hash),
        escape(&s.language),
        escape(&s.visibility),
        escape(&s.parent),
        escape(&s.docstring),
        escape(&s.parameters),
        escape(&s.return_type),
        escape(&s.scip_id),
    )
}
