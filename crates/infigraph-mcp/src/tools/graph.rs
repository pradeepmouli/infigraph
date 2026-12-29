use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;

use infigraph_core::embed;
use infigraph_core::graph::{symbol_text, SessionStore};
use infigraph_core::multi::Registry;
use infigraph_languages::bundled_registry;

use super::helpers::{
    degrade_banner, glob_matches, open_prism_read_only, open_prism_read_only_or_degrade,
};

pub fn tool_query_graph(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let cypher = args
        .get("cypher")
        .and_then(|c| c.as_str())
        .context("missing 'cypher'")?;

    let backend = prism.backend().context("not initialized")?;

    let rows = backend.caller_query(cypher)?;
    let mut out = String::new();
    for row in &rows {
        out.push_str(&row.join(" | "));
        out.push('\n');
    }
    if out.is_empty() {
        out = "(no results)".to_string();
    }
    Ok(out)
}

pub fn tool_get_symbols_in_file(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let file = args
        .get("file")
        .and_then(|f| f.as_str())
        .context("missing 'file'")?;

    let backend = prism.backend().context("not initialized")?;

    // Each line is kind, id, lines: the id is the argument trace_callers,
    // get_code_snippet, symbol_context, find_all_references and the rest take.
    let mut out = symbol_text::symbols_in_file(&backend.symbols_in_file(file)?);
    if out.is_empty() {
        out = format!("No symbols found for '{}'. Run index_project first.", file);
    }
    Ok(out)
}

pub fn tool_get_stats(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let stats = prism.stats()?;
    // #75: asked directly, so the daemon's part is fetched now, not cached.
    let degraded =
        infigraph_core::degraded::render_section(&infigraph_core::degraded::gather(prism.root()));
    // #209: what the last runs lost or refused, only when there is something
    // to say. Never in the footer, which runs after every tool call.
    let last_runs = infigraph_core::last_run::render_problems(
        &prism.root().join(".infigraph"),
        infigraph_core::last_run::now_secs(),
    );
    let body = if last_runs.is_empty() {
        format!("{stats}\n{degraded}")
    } else {
        format!("{stats}\n{degraded}\n{last_runs}")
    };
    // Asked directly, so the project that answered is always named, with the
    // linked worktrees it has (each a separate project reached with `path`).
    let linked = infigraph_core::worktree::linked_worktrees(prism.root()).unwrap_or_default();
    let worktrees = if linked.is_empty() {
        String::new()
    } else {
        format!(
            "linked worktrees: {} (each a separate project, reached with `path`)\n",
            linked.len()
        )
    };
    Ok(infigraph_docs::doc_entry::with_root_line(
        prism.root(),
        &format!("{worktrees}{body}"),
    ))
}

pub fn tool_get_code_snippet(args: &Value) -> Result<String> {
    let (prism, degrade_reason) = open_prism_read_only_or_degrade(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;

    let backend = prism.backend().context("not initialized")?;

    let detail = backend
        .find_symbol_by_id(symbol_id)?
        .context(format!("symbol '{}' not found in graph", symbol_id))?;

    // In shared-graph mode `detail.file` is namespaced (`org/repo/rel/path`), but the file
    // on disk is at `root/rel/path`. Strip the namespace prefix before joining, or the path
    // double-prefixes and the read fails.
    let rel_file = match backend.repo_filter() {
        Some(ns) => detail
            .file
            .strip_prefix(&format!("{ns}/"))
            .unwrap_or(&detail.file),
        None => &detail.file,
    };
    let file_path = if std::path::Path::new(rel_file).is_absolute() {
        PathBuf::from(rel_file)
    } else {
        prism.root().join(rel_file)
    };
    let snippet = infigraph_core::search::read_lines_from_file(
        &file_path,
        detail.start_line,
        detail.end_line,
    )?;

    let mut out = symbol_text::snippet_header(&detail);
    out.push('\n');
    out.push_str(&snippet);
    if let Some(ref reason) = degrade_reason {
        crate::banner::prepend(&mut out, &degrade_banner(reason));
    }
    Ok(out)
}

pub fn tool_list_projects(_args: &Value) -> Result<String> {
    let registry = Registry::load()?;

    if registry.repos.is_empty() {
        return Ok("No projects registered. Run index_project to index a codebase.".to_string());
    }

    let mut out = format!("Registered projects ({}):\n", registry.repos.len());
    let mut repos: Vec<_> = registry.repos.values().collect();
    repos.sort_by(|a, b| a.name.cmp(&b.name));
    for entry in &repos {
        out.push_str(&format!(
            "  {:30} {:>6} symbols  {}\n",
            entry.name,
            entry.symbol_count,
            entry.path.display()
        ));
    }
    Ok(out)
}

pub fn tool_delete_project(args: &Value) -> Result<String> {
    let path = args
        .get("path")
        .and_then(|p| p.as_str())
        .context("missing 'path' argument")?;
    let project_path = PathBuf::from(path);

    // Remove the .infigraph directory within the project
    let infigraph_dir = project_path.join(".infigraph");
    if infigraph_dir.exists() {
        std::fs::remove_dir_all(&infigraph_dir).context("failed to remove .infigraph directory")?;
    }

    // Unregister from the global registry
    let to_remove = Registry::update(|registry| Ok(registry.deregister_by_path(&project_path)))?;

    if to_remove.is_empty() {
        Ok(format!(
            "Removed .infigraph directory from {}. (Project was not in the global registry.)",
            path
        ))
    } else {
        Ok(format!(
            "Removed .infigraph directory and unregistered '{}' from global registry.",
            to_remove.join(", ")
        ))
    }
}

pub fn tool_list_languages(_args: &Value) -> Result<String> {
    let registry = bundled_registry()?;
    let mut out = String::new();
    let mut count = 0;
    for pack in registry.languages() {
        out.push_str(&format!(
            "  {:20} {}\n",
            pack.name,
            pack.extensions.join(", ")
        ));
        count += 1;
    }
    Ok(format!("Supported languages ({}):\n{}", count, out))
}

pub fn tool_get_graph_schema(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let stats = prism.stats()?;
    let backend = prism.backend().context("not initialized")?;

    let mut out = String::new();

    out.push_str("=== Node Types ===\n");
    out.push_str(&format!(
        "  Symbol  ({} nodes)  properties: id, name, kind, file, start_line, end_line, docstring\n",
        stats.symbols
    ));
    out.push_str(&format!(
        "  Module  ({} nodes)  properties: id, name, file, language\n",
        stats.modules
    ));

    out.push_str("\n=== Edge Types ===\n");
    out.push_str(&format!(
        "  CALLS     ({} edges)  Symbol -> Symbol\n",
        stats.calls
    ));
    out.push_str(&format!(
        "  INHERITS  ({} edges)  Symbol -> Symbol\n",
        stats.inherits
    ));
    out.push_str("  IMPLEMENTS            Symbol -> Symbol\n");
    out.push_str("  READS                 Symbol -> Symbol\n");
    out.push_str("  WRITES                Symbol -> Symbol\n");
    out.push_str(&format!(
        "  CONTAINS  ({} edges)  Module -> Symbol, Symbol -> Symbol\n",
        stats.contains
    ));
    out.push_str("  HAS_STATEMENT         Symbol -> Statement\n");

    out.push_str("\n=== Symbol Kinds ===\n");
    let arch = backend.get_architecture_stats()?;
    for k in &arch.kind_counts {
        out.push_str(&format!("  {:>20}: {}\n", k.kind, k.count));
    }

    Ok(out)
}

pub fn tool_symbol_context(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;

    let backend = prism.backend().context("not initialized")?;

    let detail = backend
        .find_symbol_by_id(symbol_id)?
        .context(format!("symbol '{}' not found in graph", symbol_id))?;

    let mut out = String::new();
    out.push_str(&format!("=== Symbol: {} ===\n", symbol_id));
    out.push_str(&format!("  Name:       {}\n", detail.name));
    out.push_str(&format!("  Kind:       {}\n", detail.kind));
    out.push_str(&format!("  File:       {}\n", detail.file));
    out.push_str(&format!(
        "  Lines:      {}-{}\n",
        detail.start_line, detail.end_line
    ));

    if let Ok(Some(meta)) = backend.symbol_metadata(symbol_id) {
        if !meta.docstring.is_empty() {
            out.push_str(&format!("  Docstring:  {}\n", meta.docstring));
        }
        if let (Some(pid), Some(pname)) = (&meta.parent_id, &meta.parent_name) {
            out.push_str(&format!("  Parent:     {} ({})\n", pname, pid));
        }
    }

    let callers = backend.callers_of(symbol_id)?;
    out.push_str(&format!("\n  Callers ({}):\n", callers.len()));
    if callers.is_empty() {
        out.push_str("    (none)\n");
    } else {
        for c in &callers {
            out.push_str(&format!("    {}\n", c));
        }
    }

    let callees = backend.callees_of(symbol_id)?;
    out.push_str(&format!("\n  Callees ({}):\n", callees.len()));
    if callees.is_empty() {
        out.push_str("    (none)\n");
    } else {
        for c in &callees {
            out.push_str(&format!("    {}\n", c));
        }
    }

    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    auto_inject_session_context(path, &detail.name, &mut out);

    Ok(out)
}

pub fn tool_detect_routes(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let routes = infigraph_core::routes::detect_routes(backend)?;
    Ok(infigraph_core::routes::format_routes(&routes))
}

pub fn tool_find_all_references(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let symbol_id = args
        .get("symbol_id")
        .and_then(|v| v.as_str())
        .context("missing 'symbol_id'")?;

    let refs = backend.find_all_references(symbol_id)?;
    if refs.is_empty() {
        return Ok(format!("No references found for '{}'", symbol_id));
    }

    Ok(symbol_text::references(symbol_id, &refs))
}

pub fn tool_get_api_surface(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let file_filter = args.get("file").and_then(|v| v.as_str());
    let include_tests = args
        .get("include_tests")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let mut syms = backend.get_api_surface_filtered(include_tests)?;
    if let Some(f) = file_filter {
        syms.retain(|s| s.file.contains(f));
    }

    if syms.is_empty() {
        return Ok("No public symbols found. Ensure project is indexed.".to_string());
    }

    Ok(symbol_text::api_surface(&syms))
}

pub fn tool_get_file_deps(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let file = args
        .get("file")
        .and_then(|v| v.as_str())
        .context("missing 'file'")?;

    let deps = backend.get_file_deps(file)?;
    let mut out = format!("File dependencies for '{}':\n\n", file);

    out.push_str(&format!("Imports ({}):\n", deps.imports.len()));
    for f in &deps.imports {
        out.push_str(&format!("  → {}\n", f));
    }
    if deps.imports.is_empty() {
        out.push_str("  (none)\n");
    }

    out.push_str(&format!("\nImported by ({}):\n", deps.imported_by.len()));
    for f in &deps.imported_by {
        out.push_str(&format!("  ← {}\n", f));
    }
    if deps.imported_by.is_empty() {
        out.push_str("  (none)\n");
    }

    Ok(out)
}

pub fn tool_get_type_hierarchy(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let symbol_id = args
        .get("symbol_id")
        .and_then(|v| v.as_str())
        .context("missing 'symbol_id'")?;
    let depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(5) as u32;

    let hier = backend.get_type_hierarchy(symbol_id, depth)?;
    Ok(symbol_text::type_hierarchy(&hier))
}

pub fn tool_get_test_coverage(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let file_filter = args.get("file").and_then(|v| v.as_str());
    let mut cov = backend.get_test_coverage()?;

    if let Some(f) = file_filter {
        cov.covered.retain(|s| s.file.contains(f));
        cov.uncovered.retain(|s| s.file.contains(f));
        let total = cov.covered.len() + cov.uncovered.len();
        cov.coverage_pct = (cov.covered.len() * 100).checked_div(total).unwrap_or(0);
        cov.covered_count = cov.covered.len();
        cov.uncovered_count = cov.uncovered.len();
    }

    Ok(symbol_text::test_coverage(&cov))
}

pub fn tool_get_complexity(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let threshold = args.get("threshold").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
    let file_filter = args.get("file").and_then(|v| v.as_str());

    let rows = backend.get_complexity_ranking(file_filter)?;

    if rows.is_empty() {
        return Ok("No function/method symbols found. Run index_project first.".to_string());
    }

    Ok(symbol_text::complexity(&rows, threshold))
}

pub fn tool_get_skeleton(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let file = args
        .get("file")
        .and_then(|v| v.as_str())
        .context("missing 'file'")?;

    backend.skeleton(file)
}

pub fn tool_get_doc_context(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;

    let backend = prism.backend().context("not initialized")?;

    let detail = backend
        .find_symbol_by_id(symbol_id)?
        .context(format!("symbol '{}' not found", symbol_id))?;

    let mut out = symbol_text::doc_context_header(&detail);
    out.push('\n');

    if let Ok(Some(meta)) = backend.symbol_metadata(symbol_id) {
        if !meta.docstring.is_empty() {
            out.push_str(&format!("Doc:   {}\n", meta.docstring));
        }
        if meta.complexity > 1 {
            out.push_str(&format!("Complexity: {}\n", meta.complexity));
        }
    }

    // The documents that describe this symbol come first: the rationale is
    // what an agent about to edit it needs before the code.
    let linked = infigraph_docs::linked::lookup(
        prism.root(),
        backend,
        symbol_id,
        &detail.file,
        (detail.start_line as usize, detail.end_line as usize),
    );
    out.push_str(&linked.render_entries());

    let file_path = if std::path::Path::new(&detail.file).is_absolute() {
        PathBuf::from(&detail.file)
    } else {
        prism.root().join(&detail.file)
    };
    if let Ok(source) = std::fs::read_to_string(&file_path) {
        let lines: Vec<&str> = source.lines().collect();
        let start = (detail.start_line as usize).saturating_sub(1);
        let end = (detail.end_line as usize).min(lines.len());
        if start < end {
            out.push_str("\nSource:\n```\n");
            for (i, line) in lines[start..end].iter().enumerate() {
                out.push_str(&format!("{:4}  {}\n", start + i + 1, line));
            }
            out.push_str("```\n");
        }
    }

    let callers = backend.callers_of(symbol_id)?;
    out.push_str(&format!("\nCallers ({}):\n", callers.len()));
    if callers.is_empty() {
        out.push_str("  (none — possible entry point or dead code)\n");
    } else {
        for c in &callers {
            out.push_str(&format!("  {}\n", c));
        }
    }

    let callees = backend.callees_of(symbol_id)?;
    out.push_str(&format!("\nCallees ({}):\n", callees.len()));
    if callees.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for c in &callees {
            out.push_str(&format!("  {}\n", c));
        }
    }

    out.push_str(&linked.render_mentions());

    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    auto_inject_session_context(path, &detail.name, &mut out);

    Ok(out)
}

fn auto_inject_session_context(path: &str, symbol_name: &str, main_output: &mut String) {
    let root = PathBuf::from(path);
    let emb_path = root
        .join(".infigraph")
        .join("sessions")
        .join("embeddings.bin");

    if !emb_path.exists() {
        return;
    }

    let emb_store = match embed::load_embeddings(&emb_path) {
        Ok(s) if !s.is_empty() => s,
        _ => return,
    };

    let embedder = embed::code_embedder();
    let query_vec = match embedder.embed(symbol_name) {
        Ok(v) if !v.is_empty() => v,
        _ => return,
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let store = match SessionStore::open(&root) {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut scored: Vec<(f32, String)> = emb_store
        .iter()
        .map(|(id, vec)| (embed::cosine_similarity(&query_vec, vec), id.clone()))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let max_inject_len = main_output.len() / 5; // 20% budget
    let mut injected_len = 0;

    for (score, session_id) in &scored {
        if *score < 0.7 {
            break;
        }

        let session = match store.load(session_id) {
            Ok(Some(s)) => s,
            _ => continue,
        };

        let confidence = session.compute_confidence(now);
        if confidence < 0.5 {
            continue;
        }

        let mut snippet = String::new();
        if !session.decisions.is_empty() {
            snippet.push_str(&format!("Decisions: {}\n", session.decisions));
        }
        if !session.constraints.is_empty() {
            snippet.push_str(&format!("Constraints: {}\n", session.constraints));
        }
        if !session.summary.is_empty() && snippet.is_empty() {
            snippet.push_str(&format!("Summary: {}\n", session.summary));
        }

        if snippet.is_empty() {
            continue;
        }

        if injected_len + snippet.len() > max_inject_len {
            break;
        }

        if injected_len == 0 {
            main_output.push_str("\n**Prior context:**\n");
        }

        let label = if session.name.is_empty() {
            session.id.clone()
        } else {
            format!("{} ({})", session.name, session.id)
        };
        main_output.push_str(&format!(
            "  [{}] (confidence: {:.2}): {}\n",
            label,
            confidence,
            snippet.trim()
        ));
        injected_len += snippet.len();

        let _ = store.touch_session(session_id);
    }
}

pub fn tool_list_files(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let all_files = backend.list_indexed_files()?;
    if all_files.is_empty() {
        return Ok("No files indexed. Run index_project first.".to_string());
    }

    let glob = args.get("glob").and_then(|g| g.as_str()).unwrap_or("");

    let files: Vec<&str> = all_files
        .iter()
        .map(|s| s.as_str())
        .filter(|f| glob.is_empty() || glob_matches(glob, f))
        .collect();

    // Said rather than left empty: an empty reply reads as a tool that did
    // nothing, and the search-fallback hook matches this line.
    if files.is_empty() {
        return Ok(format!("No files match '{glob}'."));
    }
    Ok(files.join("\n"))
}

pub fn tool_generate_test_context(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not initialized")?;

    let file_filter = args.get("file").and_then(|v| v.as_str());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let test_type = args.get("test_type").and_then(|v| v.as_str());

    let ctx = backend.generate_test_context(file_filter, limit, test_type)?;

    Ok(symbol_text::test_context(&ctx, prism.root()))
}

pub fn tool_generate_sequence_diagram(args: &Value) -> Result<String> {
    let prism = open_prism_read_only(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|v| v.as_str())
        .context("missing 'symbol_id' argument")?;
    let depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
    let backend = prism.backend().context("not initialized")?;
    infigraph_core::sequence::generate_sequence_mermaid(backend, symbol_id, depth)
}
