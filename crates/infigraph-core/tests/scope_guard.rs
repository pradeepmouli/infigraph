//! Guards the worktree scope (`graph::scope`): a statement that names rows of the code
//! graph says which view it reads or writes.
//!
//! This walks the non-test sources of the crates that build Cypher and looks at every
//! string literal that is a statement (`MATCH`, `MERGE` or `CREATE` on a pattern) naming a
//! scoped node table or an edge. Such a literal has to carry the scope: `views` in its
//! text, or a predicate local in its format arguments, which by convention is named
//! `in_view...` (from `Scope::holds`) or `each_hop` (from `Scope::each_hop`). Anything
//! else is listed in [`ALLOWED`] with the reason it is right as it stands.
//!
//! The guard reads text, so it proves that a statement mentions its scope, not that the
//! predicate is on the right variable. `tests/scope_leak.rs` is the test of that.

use std::path::{Path, PathBuf};

use infigraph_core::graph::SCOPED_NODE_TABLES;

/// Crates whose sources build statements for the embedded code graph.
const CRATES: &[&str] = &[
    "infigraph-core",
    "infigraph-cli",
    "infigraph-mcp",
    // Its own store is the document graph, but its link checks read the code graph.
    "infigraph-docs",
];

/// Files for stores that have no `views` column, or that this part leaves unscoped.
const UNSCOPED_FILES: &[(&str, &str)] = &[
    (
        "infigraph-core/src/graph/neo4j_backend.rs",
        "Neo4j: no `views` column, and it cannot take the bit test",
    ),
    (
        "infigraph-core/src/graph/cozo_store.rs",
        "Cozo: not Cypher, and no `views` column",
    ),
    (
        "infigraph-core/src/multi/combined.rs",
        "a group's combined graph: a store of its own, built from whole repositories",
    ),
    (
        "infigraph-core/src/graph/session_store.rs",
        "the session store: another database with its own tables",
    ),
    (
        "infigraph-cli/src/bin/kuzu_to_cozo.rs",
        "a one-off converter that copies a whole graph into Cozo, every view of it",
    ),
    (
        "infigraph-core/src/graph/store_bench.rs",
        "the write benchmark's own scratch tables",
    ),
    (
        "infigraph-docs/src/store.rs",
        "the document graph: another database, with tables of its own",
    ),
    (
        "infigraph-docs/src/query.rs",
        "the document graph: another database, with tables of its own",
    ),
    (
        "infigraph-docs/src/neo4j_store.rs",
        "the document graph: another database, with tables of its own",
    ),
    (
        "infigraph-docs/src/combined.rs",
        "the document graph: another database, with tables of its own",
    ),
    (
        "infigraph-docs/src/chunk_store.rs",
        "the document graph: another database, with tables of its own",
    ),
    (
        "infigraph-docs/src/row_write.rs",
        "the document graph: another database, with tables of its own",
    ),
];

/// Statements that are right without the scope: `(file, a piece of the statement, why)`.
/// A piece is matched against the literal with its whitespace collapsed.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "infigraph-core/src/graph/id_scheme.rs",
        "MATCH (s:Symbol) RETURN count(*)",
        "the id scheme is a property of the graph file: every view's symbols count, and the \
         count also runs on a graph from before `views`",
    ),
    (
        "infigraph-core/src/probe.rs",
        "MATCH (s:Symbol) RETURN s.id, s.name, s.file",
        "the health probe asks whether the file reads at all, and runs on unmigrated graphs",
    ),
    (
        "infigraph-core/src/graph/store_parquet.rs",
        "MATCH (f:Folder) RETURN f.id LIMIT 1",
        "asks whether the graph holds any folder yet, to pick the load path: any view's will do",
    ),
    (
        "infigraph-core/src/export/mod.rs",
        "CREATE (:Module {{id: '{id}'",
        "text written into an export file for another database, not run on this graph",
    ),
    (
        "infigraph-core/src/export/mod.rs",
        "CREATE (:Symbol {{id: '{id}'",
        "text written into an export file for another database, not run on this graph",
    ),
    (
        "infigraph-core/src/export/mod.rs",
        "CREATE (a)-[:CONTAINS]->(b);",
        "text written into an export file for another database, not run on this graph",
    ),
    (
        "infigraph-core/src/export/mod.rs",
        "CREATE (a)-[:{label}]->(b);",
        "text written into an export file for another database, not run on this graph",
    ),
    (
        "infigraph-core/src/graph/edge_census.rs",
        "RETURN '{table}' AS t, count(r) AS rows, count(DISTINCT a.id + '|' + b.id) AS pairs",
        "the duplicate-edge census is maintenance over the whole store",
    ),
    (
        "infigraph-core/src/graph/compaction.rs",
        "MATCH (n:{t}) RETURN CAST(count(*) AS INT64)",
        "rows per table against pages per table: storage accounting over the whole store",
    ),
    (
        "infigraph-core/src/structured/ingest.rs",
        "CREATE (:{} {{{}}})",
        "a row of a structured-data schema's own table, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/ingest.rs",
        "MATCH (a:{} {{id: '{}'}}), (b:{} {{id: '{}'}})",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/carry.rs",
        "MATCH (n:{}) RETURN n.id{wanted}",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/carry.rs",
        "MATCH (a:{})-[e:{}]->(b:{}) RETURN a.id, b.id{wanted}",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/carry.rs",
        "MERGE (n:{} {{id: '{}'}}){}",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/carry.rs",
        "MATCH (x:{table} {{id: '{}'}}) RETURN x.id",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
    (
        "infigraph-core/src/structured/carry.rs",
        "MATCH (a:{} {{id: '{}'}}), (b:{} {{id: '{}'}}) MERGE (a)-[e:{}]->(b){}",
        "rows of a structured-data schema's own tables, which this part does not scope",
    ),
];

/// How many entries [`ALLOWED`] has. A statement added to the list is a statement that
/// runs across views: changing this number is meant to be seen in review.
const ALLOWED_COUNT: usize = 16;

/// A floor on the scoped statements the walk finds, well under today's count.
const SCOPED_STATEMENTS_AT_LEAST: usize = 200;

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The string literals of `text` that are not in test code, each with the line it starts
/// on. A `\` at the end of a line joins the literal as the compiler does. Test code is a
/// block under `#[cfg(test)]` (or any `cfg` that names `test`) or under `#[test]`.
fn literals(text: &str) -> Vec<(usize, String)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    let mut depth = 0usize;
    // Set by a test attribute until the block it gates opens (or a `;` ends the item).
    let mut test_item_ahead = false;
    // The brace depth outside the test block being skipped.
    let mut in_test_block: Option<usize> = None;

    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = text[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |e| i + 2 + e + 2);
                line += text[i..end].matches('\n').count();
                i = end;
            }
            b'#' if bytes.get(i + 1) == Some(&b'[') => {
                let end = text[i..].find(']').map_or(bytes.len(), |e| i + e + 1);
                let attribute = &text[i..end];
                if attribute == "#[test]"
                    || (attribute.starts_with("#[cfg(")
                        && attribute.contains("test")
                        && !attribute.contains("not(test"))
                {
                    test_item_ahead = true;
                }
                line += attribute.matches('\n').count();
                i = end;
            }
            b'{' => {
                if test_item_ahead && in_test_block.is_none() {
                    in_test_block = Some(depth);
                }
                test_item_ahead = false;
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if in_test_block == Some(depth) {
                    in_test_block = None;
                }
                i += 1;
            }
            b';' => {
                test_item_ahead = false;
                i += 1;
            }
            b'\'' => {
                // A char literal ('x', '\n', '\u{1F600}') or a lifetime ('a).
                let rest = &text[i + 1..];
                let mut chars = rest.char_indices();
                match chars.next() {
                    Some((_, '\\')) => {
                        let close = rest[1..].find('\'').map_or(rest.len(), |e| e + 2);
                        i += 1 + close;
                    }
                    Some((_, c)) if rest[c.len_utf8()..].starts_with('\'') => {
                        i += 1 + c.len_utf8() + 1;
                    }
                    _ => i += 1,
                }
            }
            b'r' | b'b' if i == 0 || !is_ident(bytes[i - 1]) => {
                // r"..", r#".."#, br"..", b".." or just an identifier starting with r or b.
                let mut j = i + 1;
                if byte == b'b' && bytes.get(j) == Some(&b'r') {
                    j += 1;
                }
                let raw = byte == b'r' || j > i + 1;
                let hashes = if raw {
                    bytes[j..].iter().take_while(|b| **b == b'#').count()
                } else {
                    0
                };
                if raw && bytes.get(j + hashes) == Some(&b'"') {
                    let start = j + hashes + 1;
                    let close = format!("\"{}", "#".repeat(hashes));
                    let end = text[start..]
                        .find(&close)
                        .map_or(bytes.len(), |e| start + e);
                    if in_test_block.is_none() {
                        out.push((line, text[start..end].to_string()));
                    }
                    let after = (end + close.len()).min(bytes.len());
                    line += text[i..after].matches('\n').count();
                    i = after;
                } else {
                    i += 1;
                }
            }
            b'"' => {
                let started_on = line;
                let mut literal = String::new();
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b'"' {
                    if bytes[j] == b'\\' {
                        if bytes.get(j + 1) == Some(&b'\n') {
                            line += 1;
                            j += 2;
                            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n') {
                                if bytes[j] == b'\n' {
                                    line += 1;
                                }
                                j += 1;
                            }
                        } else {
                            let escaped = text[j + 1..].chars().next().map_or(0, char::len_utf8);
                            literal.push_str(&text[j..j + 1 + escaped]);
                            j += 1 + escaped;
                        }
                        continue;
                    }
                    let c = text[j..].chars().next().unwrap();
                    if c == '\n' {
                        line += 1;
                    }
                    literal.push(c);
                    j += c.len_utf8();
                }
                if in_test_block.is_none() {
                    out.push((started_on, literal));
                }
                i = j + 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// `keyword` as a word, followed by a pattern's opening parenthesis.
fn opens_a_pattern(statement: &str, keyword: &str) -> bool {
    let bytes = statement.as_bytes();
    statement.match_indices(keyword).any(|(at, _)| {
        let before_ok = at == 0 || !is_ident(bytes[at - 1]);
        let after = statement[at + keyword.len()..].trim_start();
        // `MATCH (a)...`, or a named path: `MATCH p = (a)...`.
        let after = after
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
            .trim_start()
            .trim_start_matches('=')
            .trim_start();
        before_ok && after.starts_with('(')
    })
}

fn names_a_scoped_table(statement: &str) -> bool {
    SCOPED_NODE_TABLES.iter().any(|table| {
        let label = format!(":{table}");
        statement.match_indices(&label).any(|(at, _)| {
            statement.as_bytes()[at + label.len()..]
                .first()
                .is_none_or(|next| !is_ident(*next))
        })
    })
}

/// A node pattern whose label is filled in at run time, `(n:{table})`: it may be a scoped
/// table, so it counts as one.
fn names_a_table_chosen_at_run_time(statement: &str) -> bool {
    let bytes = statement.as_bytes();
    statement.match_indices(":{").any(|(at, _)| {
        let variable_starts = bytes[..at]
            .iter()
            .rposition(|b| !is_ident(*b))
            .map_or(0, |i| i + 1);
        bytes.get(at + 2) != Some(&b'{')
            && variable_starts > 0
            && bytes[variable_starts - 1] == b'('
    })
}

fn names_an_edge(statement: &str) -> bool {
    statement.contains("-[") && (statement.contains("]->") || statement.contains("]-"))
}

/// A statement on rows of the code graph: it has to say which view.
fn needs_the_scope(literal: &str) -> bool {
    ["MATCH", "MERGE", "CREATE"]
        .iter()
        .any(|keyword| opens_a_pattern(literal, keyword))
        && (names_a_scoped_table(literal)
            || names_a_table_chosen_at_run_time(literal)
            || names_an_edge(literal))
}

fn carries_the_scope(literal: &str) -> bool {
    literal.contains("views") || literal.contains("{in_view") || literal.contains("{each_hop")
}

fn collapsed(literal: &str) -> String {
    literal.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// `(file, line, statement)` for every statement of the walked sources that needs the
/// scope and does not carry it, allowed or not.
fn unscoped_statements() -> Vec<(String, usize, String)> {
    statements().1
}

/// How many statements of the walked sources carry the scope, and the ones that need it
/// and do not.
fn statements() -> (usize, Vec<(String, usize, String)>) {
    let crates = crates_dir();
    let mut files = Vec::new();
    for krate in CRATES {
        rust_files(&crates.join(krate).join("src"), &mut files);
    }
    files.sort();
    let mut found = Vec::new();
    let mut scoped = 0;
    for file in files {
        let rel = file
            .strip_prefix(&crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let name = file.file_name().unwrap().to_string_lossy();
        let is_test_file =
            name == "tests.rs" || name.ends_with("_tests.rs") || rel.contains("/tests/");
        if is_test_file || UNSCOPED_FILES.iter().any(|(unscoped, _)| *unscoped == rel) {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for (line, literal) in literals(&text) {
            if !needs_the_scope(&literal) {
                continue;
            }
            if carries_the_scope(&literal) {
                scoped += 1;
            } else {
                found.push((rel.clone(), line, collapsed(&literal)));
            }
        }
    }
    (scoped, found)
}

fn allowed(file: &str, statement: &str) -> bool {
    ALLOWED
        .iter()
        .any(|(allowed_file, piece, _)| *allowed_file == file && statement.contains(piece))
}

#[test]
fn every_statement_on_the_code_graph_carries_its_scope() {
    let (scoped, unscoped) = statements();
    // The walk sees the statements at all: a reader that finds none would pass too.
    assert!(
        scoped >= SCOPED_STATEMENTS_AT_LEAST,
        "the guard found only {scoped} scoped statements: its reader or its walk is broken"
    );
    let offenders: Vec<String> = unscoped
        .into_iter()
        .filter(|(file, _, statement)| !allowed(file, statement))
        .map(|(file, line, statement)| format!("{file}:{line}: {statement}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "these statements name rows of the code graph and do not say which view they are \
         for. Add the predicate from `Scope::holds` (a local named `in_view...`) or \
         `Scope::each_hop`, and stamp `views` on what a statement creates: see the rule in \
         graph/scope.rs. A statement that is right across views goes in ALLOWED in \
         tests/scope_guard.rs with its reason.\n{}",
        offenders.join("\n")
    );
}

/// The allow list must not rot or grow unseen.
#[test]
fn the_allow_list_is_what_it_was_reviewed_as() {
    assert_eq!(
        ALLOWED.len(),
        ALLOWED_COUNT,
        "ALLOWED changed: a statement that runs across views was added or removed. Say so \
         in the pull request and update ALLOWED_COUNT."
    );
    let found = unscoped_statements();
    for (file, piece, why) in ALLOWED {
        assert!(
            found
                .iter()
                .any(|(found_file, _, statement)| found_file == file && statement.contains(piece)),
            "{file} no longer has an unscoped statement containing `{piece}`: drop it from \
             ALLOWED ({why})"
        );
    }
    let crates = crates_dir();
    for (file, why) in UNSCOPED_FILES {
        assert!(
            crates.join(file).is_file(),
            "{file} is listed as unscoped and is gone ({why})"
        );
    }
}

/// The guard's own reader: it finds a statement, joins continued lines, and leaves test
/// code and comments out.
#[test]
fn the_reader_finds_statements_outside_test_code() {
    let source = r##"
fn read(b: &B) {
    // "MATCH (s:Symbol) RETURN s.id" in a comment is not a statement
    let c = 'x';
    let q = "MATCH (s:Symbol) \
             WHERE s.kind = 'Function' RETURN s.id";
    let raw = r#"MATCH (a)-[r:CALLS]->(b) RETURN count(r)"#;
    let scoped = format!("MATCH (s:Symbol) WHERE {in_view} RETURN s.id");
    let stamped = "CREATE (:Symbol {id: 'x', views: 1})";
    let ddl = "CREATE NODE TABLE Symbol(id STRING)";
    let meta = "MATCH (g:GraphMeta) RETURN g.schema_version";
    let any_table = format!("MATCH (n:{table}) RETURN count(n)");
    let path = "MATCH p = (a:Symbol)-[:CALLS*]->(b) RETURN length(p)";
    let by_id = format!("MATCH (g:GraphMeta {{id:{id}}}) RETURN g.id");
}

#[cfg(test)]
mod tests {
    fn t() { let q = "MATCH (s:Symbol) RETURN s.name"; }
}

fn after_the_tests<'a>(x: &'a str) {
    let late = "MATCH (m:Module) RETURN m.id";
}
"##;
    let unscoped: Vec<(usize, String)> = literals(source)
        .into_iter()
        .filter(|(_, literal)| needs_the_scope(literal) && !carries_the_scope(literal))
        .map(|(line, literal)| (line, collapsed(&literal)))
        .collect();
    assert_eq!(
        unscoped,
        [
            (
                5,
                "MATCH (s:Symbol) WHERE s.kind = 'Function' RETURN s.id".to_string()
            ),
            (7, "MATCH (a)-[r:CALLS]->(b) RETURN count(r)".to_string()),
            (12, "MATCH (n:{table}) RETURN count(n)".to_string()),
            (
                13,
                "MATCH p = (a:Symbol)-[:CALLS*]->(b) RETURN length(p)".to_string()
            ),
            (23, "MATCH (m:Module) RETURN m.id".to_string()),
        ]
    );
}
