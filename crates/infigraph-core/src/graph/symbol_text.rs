//! How a symbol is written in text output. MCP and the CLI share these, so a
//! symbol reads the same from every tool and every line that names one can be
//! passed to the next call as it stands:
//!
//! ```text
//! Function crates/infigraph-core/src/graph/trace.rs::walk  L25-61
//! ```
//!
//! Kind, then the id, then the lines. The name and the file are not repeated:
//! the id starts with the file and ends with the name. Anything else a tool
//! knows about the symbol follows in parentheses, as `graph::trace` writes a
//! hop (`  (score 0.865)`, `  (complexity 8)`). A place in code is
//! `file:line — in <id of the enclosing symbol>`.

use std::path::Path;

use super::{
    ApiSymbol, ArchitectureStats, ComplexityRow, DeadCodeRow, ReferenceRow, SymbolDetail,
    SymbolRow, TestContext, TestCoverage, TypeHierarchy,
};
use crate::clone_detect::find::ClonePair;

/// `Kind id  L25-61`. A `start` of 0 leaves the lines out, an `end` of 0
/// gives `L25`, and an empty `kind` leaves the kind out.
pub fn symbol_line(kind: &str, id: &str, start: u32, end: u32) -> String {
    let mut line = match kind {
        "" => id.to_string(),
        kind => format!("{kind} {id}"),
    };
    match (start, end) {
        (0, _) => {}
        (start, 0) => line.push_str(&format!("  L{start}")),
        (start, end) => line.push_str(&format!("  L{start}-{end}")),
    }
    line
}

/// `line` with one more fact about the symbol after it: `line  (extra)`.
pub fn with_extra(line: &str, extra: &str) -> String {
    format!("{line}  ({extra})")
}

/// A place in code: `file:line — in <enclosing symbol id>`.
pub fn reference_line(file: &str, line: u32, enclosing_id: &str) -> String {
    match enclosing_id {
        "" => format!("{file}:{line}"),
        id => format!("{file}:{line} \u{2014} in {id}"),
    }
}

/// Every symbol of one file, a line each.
pub fn symbols_in_file(rows: &[SymbolRow]) -> String {
    rows.iter()
        .map(|s| symbol_line(&s.kind, &s.id, s.start_line, s.end_line) + "\n")
        .collect()
}

fn detail_line(symbol: &SymbolDetail) -> String {
    symbol_line(&symbol.kind, &symbol.id, symbol.start_line, symbol.end_line)
}

/// The comment line above a snippet of a symbol's source.
pub fn snippet_header(symbol: &SymbolDetail) -> String {
    format!("// {}", detail_line(symbol))
}

/// The first line of a symbol's doc context.
pub fn doc_context_header(symbol: &SymbolDetail) -> String {
    format!("=== {} ===", detail_line(symbol))
}

/// Every place that refers to `symbol_id`. A reference from code no symbol
/// encloses has only the name the graph gave its caller.
pub fn references(symbol_id: &str, refs: &[ReferenceRow]) -> String {
    let mut out = format!("References to '{}' ({} total):\n\n", symbol_id, refs.len());
    for r in refs {
        let enclosing = match r.caller_id.as_str() {
            "" => &r.caller_name,
            id => id,
        };
        out.push_str(&format!(
            "  {}\n",
            reference_line(&r.file, r.line, enclosing)
        ));
    }
    out
}

/// Public symbols, under a heading per file. Each line still carries the
/// whole id, so it can be copied as it stands.
pub fn api_surface(symbols: &[ApiSymbol]) -> String {
    let mut out = format!("API Surface ({} symbols):\n\n", symbols.len());
    let mut cur_file = "";
    for s in symbols {
        if s.file != cur_file {
            out.push_str(&format!("## {}\n", s.file));
            cur_file = &s.file;
        }
        let doc: String = s.docstring.trim_matches('\'').chars().take(80).collect();
        out.push_str(&format!("  {}", symbol_line(&s.kind, &s.id, s.line, 0)));
        if !doc.is_empty() {
            out.push_str(&format!(" \u{2014} {doc}"));
        }
        out.push('\n');
    }
    out
}

/// A type's ancestors and descendants.
pub fn type_hierarchy(hierarchy: &TypeHierarchy) -> String {
    let mut out = format!("Type hierarchy for '{}':\n\n", hierarchy.root_id);

    out.push_str(&format!("Ancestors ({}):\n", hierarchy.ancestors.len()));
    for a in &hierarchy.ancestors {
        out.push_str(&format!("  ↑ {}\n", symbol_line(&a.kind, &a.id, 0, 0)));
    }
    if hierarchy.ancestors.is_empty() {
        out.push_str("  (none — root type)\n");
    }

    out.push_str(&format!(
        "\nDescendants ({}):\n",
        hierarchy.descendants.len()
    ));
    for d in &hierarchy.descendants {
        out.push_str(&format!("  ↓ {}\n", symbol_line(&d.kind, &d.id, 0, 0)));
    }
    if hierarchy.descendants.is_empty() {
        out.push_str("  (none — leaf type)\n");
    }
    out
}

/// Which symbols a test reaches and which none does.
pub fn test_coverage(coverage: &TestCoverage) -> String {
    const UNCOVERED_SHOWN: usize = 50;
    const COVERED_SHOWN: usize = 20;
    let mut out = format!(
        "Test Coverage: {}% ({} covered, {} uncovered)\n\n",
        coverage.coverage_pct, coverage.covered_count, coverage.uncovered_count
    );

    if !coverage.uncovered.is_empty() {
        out.push_str("Uncovered symbols:\n");
        for s in coverage.uncovered.iter().take(UNCOVERED_SHOWN) {
            out.push_str(&format!(
                "  ✗ {}\n",
                symbol_line(&s.kind, &s.symbol_id, 0, 0)
            ));
        }
        if coverage.uncovered.len() > UNCOVERED_SHOWN {
            out.push_str(&format!(
                "  ... and {} more\n",
                coverage.uncovered.len() - UNCOVERED_SHOWN
            ));
        }
    }

    if !coverage.covered.is_empty() {
        out.push_str(&format!(
            "\nCovered symbols ({}):\n",
            coverage.covered.len()
        ));
        for s in coverage.covered.iter().take(COVERED_SHOWN) {
            out.push_str(&format!(
                "  ✓ {}\n",
                symbol_line(&s.kind, &s.symbol_id, 0, 0)
            ));
        }
        if coverage.covered.len() > COVERED_SHOWN {
            out.push_str(&format!(
                "  ... and {} more\n",
                coverage.covered.len() - COVERED_SHOWN
            ));
        }
    }
    out
}

fn complexity_line(row: &ComplexityRow) -> String {
    with_extra(
        &symbol_line(&row.kind, &row.id, row.start_line, 0),
        &format!("complexity {}", row.complexity),
    )
}

/// Functions by cyclomatic complexity, those at or above `threshold` first.
pub fn complexity(rows: &[ComplexityRow], threshold: u32) -> String {
    let total: u32 = rows.iter().map(|r| r.complexity).sum();
    let avg = match rows.len() {
        0 => 0.0,
        count => total as f64 / count as f64,
    };
    let hotspots: Vec<&ComplexityRow> = rows.iter().filter(|r| r.complexity >= threshold).collect();

    let mut out = format!(
        "Complexity Analysis: {} symbols, avg {:.1}, {} hotspots (>= {})\n\n",
        rows.len(),
        avg,
        hotspots.len(),
        threshold
    );
    if !hotspots.is_empty() {
        out.push_str(&format!("Hotspots (complexity >= {threshold}):\n"));
        for r in &hotspots {
            out.push_str(&format!("  {}\n", complexity_line(r)));
        }
        out.push('\n');
    }
    out.push_str("Top 20 by complexity:\n");
    for r in rows.iter().take(20) {
        let flag = if r.complexity >= threshold {
            " ⚠"
        } else {
            ""
        };
        out.push_str(&format!("  {}{flag}\n", complexity_line(r)));
    }
    out
}

/// Functions nothing calls, under the scope they were looked for in.
pub fn dead_code(rows: &[DeadCodeRow], scope: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(prefix) = scope {
        out.push_str(&format!("Scope: {prefix}\n"));
    }
    out.push_str(&format!(
        "Potentially dead code ({} symbols):\n",
        rows.len()
    ));
    for row in rows {
        out.push_str(&format!("  {}\n", symbol_line(&row.kind, &row.id, 0, 0)));
    }
    out
}

/// One pair of near-duplicate functions.
pub fn clone_pair(pair: &ClonePair) -> String {
    format!(
        "{} <-> {}  (score {:.3}, {})\n",
        pair.a.id,
        pair.b.id,
        pair.score,
        pair.signal.label()
    )
}

/// Languages, kinds, the fullest files, the most-called functions and the
/// entry points of a project.
pub fn architecture(stats: &ArchitectureStats) -> String {
    let mut out = String::new();

    out.push_str("=== Language Breakdown ===\n");
    if stats.languages.is_empty() {
        out.push_str("  (no modules indexed)\n");
    }
    for l in &stats.languages {
        out.push_str(&format!("  {:>20}: {} files\n", l.language, l.count));
    }

    out.push_str("\n=== Symbols by Kind ===\n");
    if stats.kind_counts.is_empty() {
        out.push_str("  (no symbols indexed)\n");
    }
    for k in &stats.kind_counts {
        out.push_str(&format!("  {:>20}: {}\n", k.kind, k.count));
    }

    out.push_str("\n=== Hotspot Files (most symbols) ===\n");
    if stats.hotspot_files.is_empty() {
        out.push_str("  (no symbols indexed)\n");
    }
    for (i, h) in stats.hotspot_files.iter().enumerate() {
        out.push_str(&format!(
            "  {:>2}. {:60} {} symbols\n",
            i + 1,
            h.file,
            h.count
        ));
    }

    out.push_str("\n=== Hub Functions (most callers) ===\n");
    if stats.hub_functions.is_empty() {
        out.push_str("  (no call edges found)\n");
    }
    for (i, h) in stats.hub_functions.iter().enumerate() {
        out.push_str(&format!(
            "  {:>2}. {}\n",
            i + 1,
            with_extra(
                &symbol_line(&h.kind, &h.id, 0, 0),
                &format!("{} callers", h.calls)
            )
        ));
    }

    out.push_str("\n=== Entry Points (call others, never called) ===\n");
    if stats.entry_points.is_empty() {
        out.push_str("  (none found)\n");
    }
    for row in &stats.entry_points {
        out.push_str(&format!("  {}\n", symbol_line(&row.kind, &row.id, 0, 0)));
    }
    out
}

/// What `test_context` prints at most. Its `limit` counts targets, which
/// bounds nothing: one huge function once made a 218K-character answer.
const TEST_CONTEXT_CHAR_BUDGET: usize = 40_000;
const TARGET_NAMES_MAX: usize = 20;
const TARGET_BRANCHES_MAX: usize = 40;
const TARGET_SOURCE_LINES_MAX: usize = 150;
const EXAMPLE_SOURCE_LINES_MAX: usize = 60;

/// `names` joined, or the first few and how many more `tool` lists.
fn first_names(names: &[String], tool: &str) -> String {
    let shown = names[..names.len().min(TARGET_NAMES_MAX)].join(", ");
    match names.len().saturating_sub(TARGET_NAMES_MAX) {
        0 => shown,
        more => format!("{shown}, and {more} more ({tool} lists them)"),
    }
}

/// Lines `start..=end` of `file` under `root`, numbered, in a code fence
/// indented by `indent`, the first `max_lines` of them; nothing when the file
/// cannot be read.
fn numbered_source(
    root: &Path,
    file: &str,
    start: u32,
    end: u32,
    indent: &str,
    max_lines: usize,
) -> String {
    let path = if Path::new(file).is_absolute() {
        Path::new(file).to_path_buf()
    } else {
        root.join(file)
    };
    let Ok(source) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = source.lines().collect();
    let first = (start as usize).saturating_sub(1);
    let last = (end as usize).min(lines.len());
    if first >= last {
        return String::new();
    }
    let mut out = format!("{indent}```\n");
    for (i, line) in lines[first..last].iter().take(max_lines).enumerate() {
        let line = crate::search::clip_match_line(line);
        out.push_str(&format!("{indent}{:4}  {}\n", first + i + 1, line));
    }
    if let Some(more @ 1..) = (last - first).checked_sub(max_lines) {
        out.push_str(&format!(
            "{indent}  ... {more} more lines (get_code_snippet shows the whole symbol)\n"
        ));
    }
    out.push_str(&format!("{indent}```\n"));
    out
}

/// What a test writer needs: an existing test to copy the style of, then the
/// untested symbols with their source, read under `root`.
pub fn test_context(ctx: &TestContext, root: &Path) -> String {
    let mut out = format!(
        "## Test Generation Context\n\nFramework: {}\n",
        ctx.framework
    );

    if let Some(ex) = &ctx.example_test {
        out.push_str("\n### Example Test (style reference)\n");
        out.push_str(&format!(
            "  {}\n",
            symbol_line("", &ex.symbol_id, ex.start_line, ex.end_line)
        ));
        out.push_str(&numbered_source(
            root,
            &ex.file,
            ex.start_line,
            ex.end_line,
            "",
            EXAMPLE_SOURCE_LINES_MAX,
        ));
    }

    out.push_str(&format!(
        "\n### Targets ({} uncovered symbols, priority-ranked)\n\n",
        ctx.targets.len()
    ));

    for (i, t) in ctx.targets.iter().enumerate() {
        let before = out.len();
        out.push_str(&format!(
            "{}. {}\n",
            i + 1,
            with_extra(
                &symbol_line(&t.kind, &t.symbol_id, t.start_line, t.end_line),
                &format!("priority {}", t.priority_score)
            )
        ));
        if !t.visibility.is_empty() {
            out.push_str(&format!("   visibility: {}\n", t.visibility));
        }
        if !t.parameters.is_empty() {
            out.push_str(&format!("   params: {}\n", t.parameters));
        }
        if !t.return_type.is_empty() {
            out.push_str(&format!("   returns: {}\n", t.return_type));
        }
        if t.complexity > 1 {
            out.push_str(&format!("   complexity: {}\n", t.complexity));
        }
        if !t.callers.is_empty() {
            let callers = first_names(&t.callers, "trace_callers");
            out.push_str(&format!("   callers: {callers}\n"));
        }
        if !t.callees.is_empty() {
            let callees = first_names(&t.callees, "trace_callees");
            out.push_str(&format!("   callees: {callees}\n"));
        }
        if !t.branches.is_empty() {
            out.push_str(&format!("   branches ({}):\n", t.branches.len()));
            for b in t.branches.iter().take(TARGET_BRANCHES_MAX) {
                let indent = "   ".repeat(b.depth as usize + 2);
                let condition = b.condition.split_whitespace().collect::<Vec<_>>().join(" ");
                let condition = crate::search::clip_match_line(&condition);
                if condition.is_empty() {
                    out.push_str(&format!("{}L{}: {}\n", indent, b.line, b.kind));
                } else {
                    out.push_str(&format!(
                        "{}L{}: {} ({})\n",
                        indent, b.line, b.kind, condition
                    ));
                }
            }
        }
        if let Some(more @ 1..) = t.branches.len().checked_sub(TARGET_BRANCHES_MAX) {
            out.push_str(&format!("      ... {more} more branches\n"));
        }
        out.push_str(&numbered_source(
            root,
            &t.file,
            t.start_line,
            t.end_line,
            "   ",
            TARGET_SOURCE_LINES_MAX,
        ));
        out.push('\n');
        if i > 0 && out.len() > TEST_CONTEXT_CHAR_BUDGET {
            out.truncate(before);
            out.push_str(&format!(
                "{} more targets left out to keep this answer short: name a `file` to get them.\n",
                ctx.targets.len() - i
            ));
            break;
        }
    }

    if !ctx.templates.is_empty() {
        out.push_str("\n### Framework Templates\n\n");
        for tpl in &ctx.templates {
            out.push_str(&format!("#### {} test\n", tpl.test_type));
            out.push_str(&format!("**Conventions:** {}\n\n", tpl.conventions));
            out.push_str("**Scaffold:**\n```\n");
            out.push_str(&tpl.scaffold);
            out.push_str("\n```\n\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clone_detect::find::{Side, Signal};
    use crate::graph::{CoverageRow, HierarchyNode};

    #[test]
    fn a_symbol_is_its_kind_its_id_and_its_lines() {
        assert_eq!(
            symbol_line("Function", "src/a.rs::walk", 25, 61),
            "Function src/a.rs::walk  L25-61"
        );
        assert_eq!(
            symbol_line("Variable", "src/a.rs::MAX", 11, 11),
            "Variable src/a.rs::MAX  L11-11"
        );
    }

    use crate::graph::{BranchInfo, TestTarget};

    /// A target spanning the whole of `src/big.py`, with `n` callers, callees
    /// and branches.
    fn target(name: &str, lines: u32, n: u32) -> TestTarget {
        TestTarget {
            symbol_id: format!("src/big.py::{name}"),
            name: name.into(),
            kind: "Function".into(),
            file: "src/big.py".into(),
            start_line: 1,
            end_line: lines,
            visibility: String::new(),
            parameters: String::new(),
            return_type: String::new(),
            complexity: n,
            callers: (0..n).map(|i| format!("src/c.py::caller_{i}")).collect(),
            callees: (0..n).map(|i| format!("src/d.py::callee_{i}")).collect(),
            branches: (0..n)
                .map(|i| BranchInfo {
                    kind: "If".into(),
                    condition: "x > 0".into(),
                    line: i + 1,
                    depth: 0,
                })
                .collect(),
            priority_score: 1,
        }
    }

    fn render_targets(source: &str, targets: Vec<TestTarget>) -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/big.py"), source).unwrap();
        let ctx = TestContext {
            framework: "pytest".into(),
            example_test: None,
            targets,
            templates: vec![],
        };
        test_context(&ctx, dir.path())
    }

    /// One function with thousands of branches once made a 218K-character
    /// reply out of a single target.
    #[test]
    fn one_huge_target_is_cut_and_says_what_it_left_out() {
        let source = format!("{}\n{}", "y".repeat(10_000), "x = 1\n".repeat(3_000));
        let out = render_targets(&source, vec![target("walk", 3_001, 500)]);
        assert!(out.len() < 20_000, "{}", out.len());
        for said in [
            "branches (500):",
            "... 460 more branches",
            "and 480 more (trace_callers lists them)",
            "and 480 more (trace_callees lists them)",
            "... 2851 more lines (get_code_snippet shows the whole symbol)",
            "[line cut]",
        ] {
            assert!(out.contains(said), "{said}");
        }
    }

    #[test]
    fn targets_past_the_size_budget_are_counted_not_printed() {
        let source = format!("{}\n", "x = 1  # ".repeat(10)).repeat(150);
        let targets = (0..10).map(|i| target(&format!("f{i}"), 150, 1)).collect();
        let out = render_targets(&source, targets);
        assert!(out.len() < 45_000, "{}", out.len());
        assert!(out.contains("src/big.py::f0"), "the first is always shown");
        assert!(!out.contains("src/big.py::f9"));
        assert!(
            out.contains("more targets left out to keep this answer short"),
            "{out}"
        );
    }

    #[test]
    fn what_is_not_known_is_left_out() {
        assert_eq!(
            symbol_line("Function", "src/a.rs::walk", 25, 0),
            "Function src/a.rs::walk  L25"
        );
        assert_eq!(
            symbol_line("Function", "src/a.rs::walk", 0, 0),
            "Function src/a.rs::walk"
        );
        assert_eq!(
            symbol_line("", "src/a.rs::walk", 3, 4),
            "src/a.rs::walk  L3-4"
        );
    }

    #[test]
    fn another_fact_follows_in_parentheses_as_a_hop_does() {
        let line = symbol_line("Function", "src/a.rs::walk", 25, 61);
        assert_eq!(
            with_extra(&line, "score 0.865"),
            "Function src/a.rs::walk  L25-61  (score 0.865)"
        );
    }

    #[test]
    fn a_place_in_code_names_the_symbol_around_it_by_id() {
        assert_eq!(
            reference_line("src/b.rs", 151, "src/b.rs::Tests::a_long_walk"),
            "src/b.rs:151 — in src/b.rs::Tests::a_long_walk"
        );
        assert_eq!(reference_line("src/b.rs", 3, ""), "src/b.rs:3");
    }

    #[test]
    fn a_files_symbols_are_a_line_each() {
        let rows = [
            SymbolRow {
                id: "src/a.rs::Walk".into(),
                name: "Walk".into(),
                kind: "Class".into(),
                start_line: 17,
                end_line: 20,
            },
            SymbolRow {
                id: "src/a.rs::Walk::new".into(),
                name: "new".into(),
                kind: "Method".into(),
                start_line: 22,
                end_line: 24,
            },
        ];
        assert_eq!(
            symbols_in_file(&rows),
            "Class src/a.rs::Walk  L17-20\nMethod src/a.rs::Walk::new  L22-24\n"
        );
    }

    fn detail() -> SymbolDetail {
        SymbolDetail {
            id: "src/a.rs::Walk::new".into(),
            name: "new".into(),
            kind: "Method".into(),
            file: "src/a.rs".into(),
            start_line: 22,
            end_line: 24,
        }
    }

    #[test]
    fn a_snippet_is_headed_by_its_symbol() {
        assert_eq!(
            snippet_header(&detail()),
            "// Method src/a.rs::Walk::new  L22-24"
        );
    }

    #[test]
    fn a_doc_context_is_headed_by_its_symbol() {
        assert_eq!(
            doc_context_header(&detail()),
            "=== Method src/a.rs::Walk::new  L22-24 ==="
        );
    }

    #[test]
    fn references_name_each_enclosing_symbol_by_id() {
        let refs = [
            ReferenceRow {
                caller_id: "src/b.rs::Tests::a_long_walk".into(),
                caller_name: "a_long_walk".into(),
                file: "src/b.rs".into(),
                line: 151,
                target_id: "src/a.rs::walk".into(),
            },
            ReferenceRow {
                caller_id: String::new(),
                caller_name: "main".into(),
                file: "src/main.rs".into(),
                line: 9,
                target_id: "src/a.rs::walk".into(),
            },
        ];
        assert_eq!(
            references("src/a.rs::walk", &refs),
            "References to 'src/a.rs::walk' (2 total):\n\n  \
             src/b.rs:151 — in src/b.rs::Tests::a_long_walk\n  \
             src/main.rs:9 — in main\n"
        );
    }

    #[test]
    fn the_api_surface_prints_the_full_id_under_each_file_heading() {
        let symbols = [
            ApiSymbol {
                id: "src/a.rs::walk".into(),
                name: "walk".into(),
                kind: "Function".into(),
                file: "src/a.rs".into(),
                line: 25,
                visibility: "public".into(),
                docstring: "'Breadth-first from the starts.'".into(),
            },
            ApiSymbol {
                id: "src/a.rs::Walk".into(),
                name: "Walk".into(),
                kind: "Class".into(),
                file: "src/a.rs".into(),
                line: 17,
                visibility: "public".into(),
                docstring: String::new(),
            },
            ApiSymbol {
                id: "src/b.rs::get_users".into(),
                name: "get_users".into(),
                kind: "Route".into(),
                file: "src/b.rs".into(),
                line: 4,
                visibility: "public".into(),
                docstring: "''".into(),
            },
        ];
        assert_eq!(
            api_surface(&symbols),
            "API Surface (3 symbols):\n\n\
             ## src/a.rs\n  \
             Function src/a.rs::walk  L25 — Breadth-first from the starts.\n  \
             Class src/a.rs::Walk  L17\n\
             ## src/b.rs\n  \
             Route src/b.rs::get_users  L4\n"
        );
    }

    fn node(id: &str, kind: &str) -> HierarchyNode {
        HierarchyNode {
            id: id.into(),
            name: id.rsplit("::").next().unwrap().into(),
            kind: kind.into(),
            file: id.split("::").next().unwrap().into(),
        }
    }

    #[test]
    fn a_type_hierarchy_names_every_type_by_id() {
        let hierarchy = TypeHierarchy {
            root_id: "src/a.rs::Backend".into(),
            root_name: "Backend".into(),
            ancestors: vec![],
            descendants: vec![
                node("src/k.rs::Kuzu", "Class"),
                node("src/n.rs::Neo", "Class"),
            ],
        };
        assert_eq!(
            type_hierarchy(&hierarchy),
            "Type hierarchy for 'src/a.rs::Backend':\n\n\
             Ancestors (0):\n  (none — root type)\n\n\
             Descendants (2):\n  ↓ Class src/k.rs::Kuzu\n  ↓ Class src/n.rs::Neo\n"
        );

        let leaf = TypeHierarchy {
            root_id: "src/k.rs::Kuzu".into(),
            root_name: "Kuzu".into(),
            ancestors: vec![node("src/a.rs::Backend", "Trait")],
            descendants: vec![],
        };
        assert_eq!(
            type_hierarchy(&leaf),
            "Type hierarchy for 'src/k.rs::Kuzu':\n\n\
             Ancestors (1):\n  ↑ Trait src/a.rs::Backend\n\n\
             Descendants (0):\n  (none — leaf type)\n"
        );
    }

    fn covered(id: &str, kind: &str) -> CoverageRow {
        CoverageRow {
            symbol_id: id.into(),
            symbol_name: id.rsplit("::").next().unwrap().into(),
            kind: kind.into(),
            file: id.split("::").next().unwrap().into(),
            test_id: None,
        }
    }

    #[test]
    fn test_coverage_names_each_symbol_by_id() {
        let coverage = TestCoverage {
            covered_count: 1,
            uncovered_count: 2,
            coverage_pct: 33,
            covered: vec![covered("src/a.rs::walk", "Function")],
            uncovered: vec![
                covered("src/a.rs::Walk::new", "Method"),
                covered("src/b.rs::Other::new", "Method"),
            ],
        };
        assert_eq!(
            test_coverage(&coverage),
            "Test Coverage: 33% (1 covered, 2 uncovered)\n\n\
             Uncovered symbols:\n  \
             ✗ Method src/a.rs::Walk::new\n  \
             ✗ Method src/b.rs::Other::new\n\n\
             Covered symbols (1):\n  \
             ✓ Function src/a.rs::walk\n"
        );
    }

    #[test]
    fn a_long_coverage_list_is_cut_and_says_how_many_it_left_out() {
        let coverage = TestCoverage {
            covered_count: 21,
            uncovered_count: 51,
            coverage_pct: 29,
            covered: (0..21)
                .map(|i| covered(&format!("src/a.rs::c{i}"), "Function"))
                .collect(),
            uncovered: (0..51)
                .map(|i| covered(&format!("src/a.rs::u{i}"), "Function"))
                .collect(),
        };
        let out = test_coverage(&coverage);
        assert_eq!(out.matches("  ✗ Function src/a.rs::u").count(), 50, "{out}");
        assert_eq!(out.matches("  ✓ Function src/a.rs::c").count(), 20, "{out}");
        assert_eq!(out.matches("  ... and 1 more\n").count(), 2, "{out}");
    }

    fn complex(id: &str, kind: &str, line: u32, complexity: u32) -> ComplexityRow {
        ComplexityRow {
            id: id.into(),
            kind: kind.into(),
            name: id.rsplit("::").next().unwrap().into(),
            file: id.split("::").next().unwrap().into(),
            start_line: line,
            complexity,
        }
    }

    #[test]
    fn complexity_follows_the_symbol_it_measures() {
        let rows = [
            complex("src/a.rs::walk", "Function", 25, 12),
            complex("src/a.rs::Walk::new", "Method", 3, 2),
        ];
        assert_eq!(
            complexity(&rows, 10),
            "Complexity Analysis: 2 symbols, avg 7.0, 1 hotspots (>= 10)\n\n\
             Hotspots (complexity >= 10):\n  \
             Function src/a.rs::walk  L25  (complexity 12)\n\n\
             Top 20 by complexity:\n  \
             Function src/a.rs::walk  L25  (complexity 12) ⚠\n  \
             Method src/a.rs::Walk::new  L3  (complexity 2)\n"
        );
    }

    #[test]
    fn complexity_without_a_hotspot_has_no_hotspot_section() {
        let out = complexity(&[complex("src/a.rs::f", "Function", 1, 2)], 10);
        assert_eq!(
            out,
            "Complexity Analysis: 1 symbols, avg 2.0, 0 hotspots (>= 10)\n\n\
             Top 20 by complexity:\n  \
             Function src/a.rs::f  L1  (complexity 2)\n"
        );
    }

    fn dead(id: &str, kind: &str) -> DeadCodeRow {
        DeadCodeRow {
            id: id.into(),
            name: id.rsplit("::").next().unwrap().into(),
            kind: kind.into(),
            file: id.split("::").next().unwrap().into(),
        }
    }

    #[test]
    fn dead_code_names_each_symbol_by_id() {
        let rows = [
            dead("src/a.rs::unused", "Function"),
            dead("src/a.rs::Walk::gone", "Method"),
        ];
        assert_eq!(
            dead_code(&rows, Some("src")),
            "Scope: src\n\
             Potentially dead code (2 symbols):\n  \
             Function src/a.rs::unused\n  \
             Method src/a.rs::Walk::gone\n"
        );
        assert_eq!(
            dead_code(&rows[..1], None),
            "Potentially dead code (1 symbols):\n  Function src/a.rs::unused\n"
        );
    }

    #[test]
    fn a_clone_pair_is_two_ids_then_how_alike_they_are() {
        let pair = ClonePair {
            score: 0.9534,
            signal: Signal::BodyEmbedding,
            overlap: Some(0.8),
            a: Side {
                id: "src/a.rs::load".into(),
                name: "load".into(),
                file: "src/a.rs".into(),
            },
            b: Side {
                id: "src/b.rs::Store::load".into(),
                name: "load".into(),
                file: "src/b.rs".into(),
            },
        };
        assert_eq!(
            clone_pair(&pair),
            "src/a.rs::load <-> src/b.rs::Store::load  (score 0.953, body-embedding)\n"
        );
    }

    #[test]
    fn hub_functions_and_entry_points_are_named_by_id() {
        use crate::graph::{FileHotspot, HubFunction, KindCount, LanguageCount};
        let stats = ArchitectureStats {
            languages: vec![LanguageCount {
                language: "rust".into(),
                count: 3,
            }],
            kind_counts: vec![KindCount {
                kind: "Function".into(),
                count: 9,
            }],
            hotspot_files: vec![FileHotspot {
                file: "src/a.rs".into(),
                count: 7,
            }],
            hub_functions: vec![HubFunction {
                id: "src/a.rs::Walk::new".into(),
                kind: "Method".into(),
                name: "new".into(),
                file: "src/a.rs".into(),
                calls: 12,
            }],
            entry_points: vec![dead("src/main.rs::main", "Function")],
        };
        assert_eq!(
            architecture(&stats),
            "=== Language Breakdown ===\n                  rust: 3 files\n\n\
             === Symbols by Kind ===\n              Function: 9\n\n\
             === Hotspot Files (most symbols) ===\n   \
             1. src/a.rs                                                     7 symbols\n\n\
             === Hub Functions (most callers) ===\n   \
             1. Method src/a.rs::Walk::new  (12 callers)\n\n\
             === Entry Points (call others, never called) ===\n  \
             Function src/main.rs::main\n"
        );
    }

    #[test]
    fn an_empty_project_says_so_in_each_section() {
        let stats = ArchitectureStats {
            languages: vec![],
            kind_counts: vec![],
            hotspot_files: vec![],
            hub_functions: vec![],
            entry_points: vec![],
        };
        assert_eq!(
            architecture(&stats),
            "=== Language Breakdown ===\n  (no modules indexed)\n\n\
             === Symbols by Kind ===\n  (no symbols indexed)\n\n\
             === Hotspot Files (most symbols) ===\n  (no symbols indexed)\n\n\
             === Hub Functions (most callers) ===\n  (no call edges found)\n\n\
             === Entry Points (call others, never called) ===\n  (none found)\n"
        );
    }

    #[test]
    fn a_test_target_is_named_by_id_and_shown_with_its_source() {
        use crate::graph::{BranchInfo, ExampleTest, TestTarget};
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.py"),
            "def walk(n):\n    if n:\n        return 1\n    return 0\n",
        )
        .unwrap();
        let ctx = TestContext {
            framework: "pytest".into(),
            example_test: Some(ExampleTest {
                symbol_id: "tests/test_b.py::test_other".into(),
                name: "test_other".into(),
                file: "tests/test_b.py".into(),
                start_line: 1,
                end_line: 2,
            }),
            targets: vec![TestTarget {
                symbol_id: "src/a.py::walk".into(),
                name: "walk".into(),
                kind: "Function".into(),
                file: "src/a.py".into(),
                start_line: 1,
                end_line: 4,
                visibility: "public".into(),
                parameters: "(n)".into(),
                return_type: String::new(),
                complexity: 2,
                callers: vec!["src/b.py::run".into()],
                callees: vec![],
                branches: vec![BranchInfo {
                    kind: "If".into(),
                    condition: "n".into(),
                    line: 2,
                    depth: 0,
                }],
                priority_score: 7,
            }],
            templates: vec![],
        };
        assert_eq!(
            test_context(&ctx, dir.path()),
            "## Test Generation Context\n\nFramework: pytest\n\n\
             ### Example Test (style reference)\n  \
             tests/test_b.py::test_other  L1-2\n\n\
             ### Targets (1 uncovered symbols, priority-ranked)\n\n\
             1. Function src/a.py::walk  L1-4  (priority 7)\n   \
             visibility: public\n   \
             params: (n)\n   \
             complexity: 2\n   \
             callers: src/b.py::run\n   \
             branches (1):\n      \
             L2: If (n)\n   \
             ```\n   \
             \x20  1  def walk(n):\n   \
             \x20  2      if n:\n   \
             \x20  3          return 1\n   \
             \x20  4      return 0\n   \
             ```\n\n"
        );
    }
}
