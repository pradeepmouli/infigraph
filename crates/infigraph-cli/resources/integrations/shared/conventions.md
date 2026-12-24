
## Working with Infigraph

### Before you change code
- **Before editing a function:** `get_doc_context` returns its source, callers and callees in one call.
- **In a linked worktree:** pass `path` = the worktree root on every Infigraph call; with none, the answer comes from the project the server started in, not the worktree you are editing.
- **Editing by script** (`sed -i`, perl, python) or renaming: `find_all_references` / `trace_callers` first for what uses the symbol, not `grep -n <name>`.
- **Before refactoring:** `find_all_references` for every place that names the symbol; before changing what it does or its signature, `transitive_impact` for everything reached through its callers. For "who calls this?" alone, `trace_callers`. Never grep for callers, and never trace call chains by hand.
- **Git changes:** `detect_changes` maps a diff to the symbols it touches and what depends on them.

### Workflows
- **Find code:** `search`, then `get_code_snippet` or `get_doc_context` for one symbol's detail.
- **Keep docs in step:** a new declaration gets its glossary entry in the same commit as the code (`doc_entry create`). Run `missing_docs` before you commit: it lists the public declarations your work adds that have no entry, in directories that already keep a glossary, each with the `doc_entry create` call that would write it. Before editing a symbol, `get_doc_context` shows its entry. After changing code, `stale_docs` (`symbol` or `path_prefix`) lists the drifted entries and the commits that changed them. Fix them with `doc_entry`: `edit` for a phrase, `replace` for a body, `rekey` after a rename, `delete` when the symbol is gone. `ack` only after reading the changed lines against the entry and finding it still right, never in bulk. After a rename or delete also `search` with `scope="docs"` for the old name: other entries mention it in prose. The repo's glossary README holds its house rules for entry text; follow them. Treat an entry as a claim to check against the code, not as fact.
- **Onboarding:** `list_projects` (don't re-index what is already indexed), then `index_project`, `get_architecture`, `get_stats`.
- **Multi-repo:** `group_create`, `group_add` for each repo, `group_index`, `group_sync`, `group_link`.

### Finishing a review or one-shot task
Save required progress, then release connections, leases and temporary sessions you explicitly created, using the owning host's supported disconnect lifecycle. This applies to Infigraph and other MCP servers. Returning a final answer does not close a host-owned stdio pipe. Do not kill a shared server or disconnect another session's clients. Hosts must release their own temporary contexts; an agent instruction cannot close a transport the host still owns.

### Subagents in an Infigraph-indexed project
Agent types without MCP access fall back to grep and glob. Do not spawn them for code tasks:
- **Explore:** use `search` (with `regex=true` to enumerate) and `get_symbols_in_file` directly.
- **Plan:** use `get_architecture`, `get_skeleton` and `get_stats` directly.
- **code-reviewer:** use `get_doc_context`, `get_code_snippet` and `review` directly.

When a task needs a subagent, use **general-purpose**: it has full MCP access.

### Verbose tools: delegate to a subagent
`get_architecture`, `transitive_impact`, `detect_dead_code`, `detect_clusters`, `detect_clones`, `export_graph`, `query_graph`, `trace_callers`/`trace_callees` on a widely used symbol, `group_query` and `group_index` return long output. Every other tool is safe to call inline.

**Reindex:** the `infigraph-reindex` skill (`/infigraph-reindex [path]` where slash commands exist) runs inline, not in a subagent, to save tokens.
