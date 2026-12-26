// std's eprintln!/eprint! are shadowed: see infigraph_core::stderr_macros.
#[macro_use(eprintln, eprint)]
#[allow(unused_imports)]
extern crate infigraph_core;

mod agent;
mod analysis_commands;
mod artifacts;
mod clone_commands;
mod commands;
mod git_commands;
mod graph_commands;
mod group_commands;
mod hooks;
mod index;
mod info_commands;
mod install;
mod pipeline_commands;
mod scip_download;
mod search_commands;
mod viz_commands;
mod worktree_commands;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use infigraph_core::lang::LanguageRegistry;
use infigraph_core::CodeIndex;
use infigraph_languages::bundled_registry;

use agent::cmd_init;
use commands::*;
use group_commands::{cmd_group, cmd_repos};
use index::{cmd_index, cmd_restore};
use install::{cmd_install, cmd_uninstall, cmd_update};

/// Build a language registry with bundled languages + grammar plugins.
/// Grammar plugins are loaded from `~/.infigraph/grammars/` and `<project>/grammars/`.
fn full_registry(project_root: Option<&Path>) -> Result<LanguageRegistry> {
    let mut registry = bundled_registry()?;
    let project_grammars = project_root.map(|r| r.join("grammars"));
    if let Err(e) = infigraph_grammar_plugin::register_grammar_plugins(
        &mut registry,
        project_grammars.as_deref(),
        project_root,
    ) {
        eprintln!("[infigraph] Warning: failed to load grammar plugins: {e}");
    }
    Ok(registry)
}

#[derive(Parser)]
#[command(
    name = "infigraph",
    version,
    about = "AST-powered code analysis and impact review"
)]
struct Cli {
    /// Project root directory (defaults to current directory)
    #[arg(short, long)]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

/// Which of several entries with one key an op means.
#[derive(clap::Args, Debug, Default)]
pub(crate) struct PickArgs {
    /// The Nth entry of the key (1-based, in file order within one document)
    #[arg(long)]
    nth: Option<usize>,
    /// The entry whose key heading is on this line
    #[arg(long)]
    line: Option<usize>,
    /// The entry whose heading carries this label (the text after the key)
    #[arg(long)]
    label: Option<String>,
    /// The document (relative path) to look in
    #[arg(long)]
    doc_file: Option<String>,
}

/// What `doc-entry` does to an entry.
#[derive(clap::Subcommand, Debug)]
pub(crate) enum DocEntryOp {
    /// Change OLD to NEW inside the entry (OLD must match once)
    Edit {
        /// The entry's symbol id, e.g. src/app.py::compute_total
        target: String,
        #[arg(long)]
        old: String,
        #[arg(long)]
        new: String,
        /// Change every match, inside the entry only
        #[arg(long)]
        replace_all: bool,
        #[command(flatten)]
        pick: PickArgs,
    },
    /// Replace the entry's lead text (or the block under one sub-heading)
    Replace {
        target: String,
        /// The prose (or use --text-file; '-' reads stdin)
        #[arg(long, conflicts_with = "text_file")]
        text: Option<String>,
        #[arg(long)]
        text_file: Option<PathBuf>,
        /// A sub-heading of the entry whose block to replace
        #[arg(long)]
        section: Option<String>,
        #[command(flatten)]
        pick: PickArgs,
    },
    /// Add an entry for a symbol that has none
    Create {
        target: String,
        #[arg(long, conflicts_with = "text_file")]
        text: Option<String>,
        #[arg(long)]
        text_file: Option<PathBuf>,
        /// The document (relative path) that gets the entry
        #[arg(long)]
        doc_file: Option<String>,
    },
    /// Point an entry at another key (a renamed or moved symbol)
    Rekey {
        target: String,
        new_target: String,
        /// Rekey even when the new key does not resolve
        #[arg(long)]
        force: bool,
        /// Also record the entry as reviewed against the new symbol
        #[arg(long)]
        ack: bool,
        #[command(flatten)]
        pick: PickArgs,
    },
    /// Remove an entry whose symbol is gone
    Delete {
        target: String,
        /// Delete even though the symbol still exists
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        pick: PickArgs,
    },
    /// Record entries as reviewed against their symbols as they are now
    Ack {
        #[arg(required = true)]
        targets: Vec<String>,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize infigraph in the current project
    Init {
        /// Associate with a repo group (writes multi-repo instructions for agents)
        #[arg(long)]
        group: Option<String>,
        /// Skip the interactive wizard (just write agent instructions)
        #[arg(long)]
        quick: bool,
        /// Auto-accept all prompts (non-interactive)
        #[arg(long, short)]
        yes: bool,
    },

    /// Parse all files and build the code graph
    Index {
        /// Deprecated: use `infigraph rebuild`
        #[arg(long, hide = true)]
        full: bool,
        /// Skip embedding generation (faster, disables semantic search)
        #[arg(long)]
        no_embed: bool,
    },

    /// Rebuild the graph from scratch and swap it in -- the repair for a
    /// graph that is corrupt, wedged, or has outgrown its size guard
    ///
    /// Unlike `index`, this builds a brand-new graph at a scratch path,
    /// takes a restore-point snapshot of the current one, atomically swaps
    /// the new one in, and re-records the growth baseline. `index --full`
    /// is the old spelling and still works.
    Rebuild {
        /// Skip embedding generation (faster, disables semantic search)
        #[arg(long)]
        no_embed: bool,
    },

    /// Re-record the growth guard's baseline from the graph as it stands now
    ///
    /// The guard (#100) refuses a write once the graph passes a multiple of
    /// its recorded healthy size -- and is past `[graph] growth_min_bytes`
    /// (128 MiB by default), below which growth is never refused as a
    /// runaway. `rebuild` re-records that baseline as one
    /// step of its work; this exposes the same step on its own, for when the
    /// current graph is known-good and a stale baseline is the only thing
    /// refusing writes. It rewrites one number in
    /// `.infigraph/graph.health.json` and touches no graph data -- so use it
    /// only on a graph you have reason to believe is healthy, since it also
    /// silences the guard for a graph that genuinely has bloated.
    RestampBaseline,

    /// Show graph statistics
    Stats,

    /// List or restore pre-write snapshots, quarantined (corrupt) graphs,
    /// and retired-previous graphs (R3.2.2). With no id, lists every
    /// restore point across all three pools, newest first. With an id
    /// (e.g. "snapshot:1787184237", copied from the list output), restores
    /// it -- the current live state is itself preserved first, so an
    /// unwanted restore can always be undone with another restore.
    Restore {
        /// Restore point id from a prior `infigraph restore` listing
        /// (e.g. "snapshot:1787184237"). Omit to just list restore points.
        id: Option<String>,
        /// Skip the confirmation prompt
        #[arg(long, short)]
        yes: bool,
    },

    /// Health checks for the infigraph installation: registry consistency,
    /// lock status, watcher liveness, disk space, sidecar freshness,
    /// toolchain validity. Defaults to the current project; --global sweeps
    /// every registered project.
    Doctor {
        /// Sweep every registered project instead of just the current one
        #[arg(long)]
        global: bool,
        /// On a terminal, list every check (sections that all passed
        /// otherwise collapse to one line)
        #[arg(long, short)]
        verbose: bool,
        /// Also judge, from git history, which glossary entries describe code
        /// that changed after they did. Slow (a blame per file; 120s, then the
        /// rest is judged per file and said to under-report), so it is opt-in
        #[arg(long)]
        docs_sync: bool,
        /// List every document key that resolves to no live symbol, one row
        /// per place it is written (key, document, line, reason), instead of
        /// the summary. Runs on the current project only.
        #[arg(long)]
        missing_symbols: bool,
        /// With --missing-symbols: print the rows as a JSON array
        #[arg(long, requires = "missing_symbols")]
        json: bool,
    },

    /// Evict registry entries for projects that no longer exist (R7.1).
    /// By default only entries whose path is gone are evicted; add
    /// --stale-days to also evict projects not reindexed in N days.
    /// Every eviction is recorded in ~/.infigraph/logs/audit.log.
    Gc {
        /// Show what would be evicted without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Also evict entries whose graph was last rebuilt at least this
        /// many days ago (recoverable: `infigraph index` re-registers)
        #[arg(long)]
        stale_days: Option<u64>,
    },

    /// Offline consistency check of this project's index (R3.4.1): the
    /// graph opens cleanly, symbol->file references hold, sidecars parse
    /// and match the graph's generation. Read-only; exit 0/1/2 =
    /// pass/warn/fail for CI use.
    Verify {
        /// On a terminal, list every check (sections that all passed
        /// otherwise collapse to one line)
        #[arg(long, short)]
        verbose: bool,
    },

    /// List all infigraph processes the durable state knows about (MCP
    /// servers, watchers/daemons, in-flight index runs) with liveness,
    /// uptime and memory -- including DEAD holders of stale locks (R2.2.4)
    Ps,

    /// Terminate an infigraph process by pid (SIGTERM; --force for
    /// SIGKILL). Refuses pids whose binary is not verifiably infigraph's,
    /// so a recycled pid never kills a bystander. Audited (R6.3).
    Kill {
        /// Process id (see `infigraph ps`)
        pid: u32,
        /// SIGKILL instead of the graceful SIGTERM
        #[arg(long)]
        force: bool,
    },

    /// List available languages
    Languages,

    /// Show symbols extracted from a file
    Symbols {
        /// File to inspect
        file: String,
    },

    /// Compact annotated file skeleton (signatures + complexity + fan-in)
    Skeleton {
        /// File to inspect
        file: String,
    },

    /// Ingest structured data using plug-n-play TOML schemas
    Ingest {
        /// Schema ID (omit to list available schemas)
        #[arg(long)]
        schema: Option<String>,
        /// Path to JSON or YAML data file
        #[arg(long)]
        data_file: Option<String>,
        /// Directory containing JSON/YAML data files
        #[arg(long)]
        source: Option<String>,
    },

    /// Run a raw Cypher query against the graph
    Query {
        /// Cypher query string
        cypher: String,
    },

    /// BM25 text search over indexed symbols
    Search {
        /// Search query
        query: String,

        /// Max results to return
        #[arg(short = 'n', long, default_value = "10")]
        limit: usize,

        /// Balance between BM25 (0.0) and vector (1.0)
        #[arg(short, long, default_value = "0.3")]
        alpha: f32,
    },

    /// Show all direct callers of a symbol
    Callers {
        /// Symbol ID (e.g. "auth.py::authenticate")
        symbol: String,

        /// Hops to follow (1 = direct only)
        #[arg(short, long, default_value = "1")]
        depth: u32,
    },

    /// Show all symbols called by a given symbol
    Callees {
        /// Symbol ID
        symbol: String,

        /// Hops to follow (1 = direct only)
        #[arg(short, long, default_value = "1")]
        depth: u32,
    },

    /// Detect potentially dead code (functions/methods with no callers)
    DeadCode {
        /// Report only symbols under this directory (or in this file),
        /// relative to the project root. Callers outside it still count.
        #[arg(long)]
        path_prefix: Option<String>,
    },

    /// Show transitive impact of changing a symbol
    Impact {
        /// Symbol ID (e.g., "auth.py::authenticate")
        symbol: String,

        /// Max traversal depth
        #[arg(short, long, default_value = "5")]
        depth: u32,
    },

    /// Install infigraph MCP server config for AI coding agents
    Install {
        /// Overwrite hooks/config even if changed since the last install
        /// (by default, a file that no longer matches what infigraph last
        /// wrote is left alone and reported with a diff)
        #[arg(long)]
        force: bool,

        /// Show what install would create, update or leave alone, with a
        /// diff for every change and every preserved hand-edited file,
        /// without writing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Uninstall infigraph MCP server config from AI coding agents
    Uninstall,

    /// Benchmark bulk write strategies (dev use)
    #[command(hide = true)]
    Bench {
        #[arg(long, default_value = "134000")]
        n: usize,
    },

    /// Benchmark Parquet vs UNWIND with real data (dev use)
    #[command(hide = true)]
    BenchParquet,

    /// Update infigraph — downloads latest binary and re-registers MCP configs
    Update,

    /// Manage repository groups for multi-repo/microservice analysis
    Group {
        #[command(subcommand)]
        action: GroupAction,
    },

    /// List all registered repositories
    Repos,

    /// Grep-like text search across project files
    SearchCode {
        /// Regex pattern to search for
        pattern: String,

        /// Optional glob filter for file paths (e.g., "*.rs", "**/*.py")
        #[arg(short = 'f', long)]
        file_pattern: Option<String>,

        /// Max results to return
        #[arg(short = 'n', long, default_value = "50")]
        limit: usize,
    },

    /// Retrieve source code for a symbol by its ID
    Snippet {
        /// Symbol ID (e.g., "auth.py::authenticate")
        symbol_id: String,
    },

    /// Show codebase architecture overview (language breakdown, hotspots, hubs, entry points)
    Architecture,

    /// Detect symbols affected by uncommitted or recent git changes
    DetectChanges {
        /// Git ref to diff against (default: HEAD)
        #[arg(short, long, default_value = "HEAD")]
        base: String,

        /// Max traversal depth for blast radius
        #[arg(short, long, default_value = "3")]
        depth: u32,
    },

    /// Detect functional modules via Louvain community detection on the call graph
    Cluster,

    /// Export the code graph in various formats
    Export {
        /// Output format: cypher, graphml, or json
        format: String,

        /// Write to file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Generate an interactive HTML graph visualization using vis.js
    #[command(alias = "viz")]
    Visualize,

    /// Generate a focused subgraph visualization centered on one symbol
    #[command(alias = "viz-sym")]
    VisualizeSymbol {
        /// Symbol ID (e.g. "src/auth.py::authenticate")
        symbol_id: String,
        /// Hop depth from the symbol
        #[arg(short, long, default_value = "2")]
        depth: u32,
    },

    /// Detect HTTP routes/endpoints from indexed code (Flask, Express, Spring, etc.)
    Routes,

    /// Import a SCIP index.scip file to enrich the graph with compiler-grade symbols
    ScipImport {
        /// Path to the index.scip file
        #[arg(short = 'i', long, default_value = "index.scip")]
        index: PathBuf,
    },

    /// Run the infigraph daemon: serves reads and writes over its local
    /// socket and watches for file changes to auto-reindex
    Daemon {
        /// Debounce interval in milliseconds
        #[arg(short, long, default_value = "500")]
        debounce: u64,
    },

    /// Stop the background auto-watcher (legacy; writes the `.infigraph/watch.stop`
    /// sentinel directly rather than going through the daemon protocol -- still honored
    /// by the daemon's coordinator alongside `daemon stop`, see cmd_watch_stop). Prefer
    /// `daemon stop`.
    WatchStop,

    /// Check if a background watcher is running
    WatchStatus,

    /// Stop the daemon process (write-serving + all watching)
    DaemonStop {
        /// Return only once the daemon process has exited, not merely
        /// accepted the stop (it releases its lock while still draining).
        /// Fails after 10s if it has not.
        #[arg(long)]
        wait: bool,
    },

    /// Restart the daemon process
    DaemonRestart,

    /// Control code-watching independently of the daemon process
    Watch {
        #[command(subcommand)]
        action: WatchCliAction,
    },

    /// Control doc-watching independently of the daemon process
    WatchDocs {
        #[command(subcommand)]
        action: WatchCliAction,
    },

    /// Index documents (Markdown, PDF, DOCX, TXT, RST, HTML, etc.) into a document graph
    IndexDocs,

    /// Force full document reindex from scratch
    ReindexDocs,

    /// Delete document index and embeddings
    CleanDocs,

    /// Search indexed documents by meaning or keywords
    SearchDocs {
        /// Search query (natural language or keywords)
        query: String,
        /// Max results
        #[arg(short, long, default_value = "10")]
        limit: usize,
    },

    /// List the glossary entries whose code changed after they did, and what
    /// changed (read-only: edit the entry in the Markdown yourself)
    StaleDocs {
        /// Only entries whose code or document lies under this path
        #[arg(long)]
        path_prefix: Option<String>,
        /// Only the entry keyed to this symbol id, with more history
        #[arg(long)]
        symbol: Option<String>,
        /// Max entries, biggest gap between code and entry first
        #[arg(short, long, default_value = "20")]
        limit: usize,
    },

    /// List the symbols this work adds that no glossary entry describes, in
    /// directories that keep a glossary (read-only; run before you commit)
    MissingDocs {
        /// Only files under this path
        #[arg(long)]
        path_prefix: Option<String>,
        /// Ref to diff from (merge-base with HEAD); default: the upstream,
        /// else origin/HEAD, main, master. HEAD means uncommitted edits only
        #[arg(long)]
        base: Option<String>,
        /// Also symbols that were changed, not added
        #[arg(long)]
        include_changed: bool,
        /// public (default) or all
        #[arg(long)]
        visibility: Option<String>,
        /// Skip declarations shorter than this many lines
        #[arg(long)]
        min_lines: Option<usize>,
        /// Max symbols to list
        #[arg(short, long, default_value = "50")]
        limit: usize,
    },

    /// Edit a glossary entry mechanically (you supply the prose): edit, replace,
    /// create, rekey, delete, or ack (record it as reviewed). Dry run unless
    /// --apply
    DocEntry {
        #[command(subcommand)]
        op: DocEntryOp,
        /// Write the change and refresh the document index (default: show the diff)
        #[arg(long, global = true)]
        apply: bool,
    },

    /// Pre-edit hook (internal): reads one tool call as JSON on stdin and, when
    /// it would edit a glossary entry by hand, prints the deny decision
    #[command(hide = true)]
    DocGuard,

    /// Answer a `grep` or `rg` command line with infigraph's text search
    /// (internal: what the enforcement hook rewrites a repo-wide grep into)
    #[command(hide = true)]
    Grep {
        /// The tool the arguments were written for: grep, egrep, fgrep or rg
        #[arg(long, default_value = "grep")]
        like: String,
        /// Only say, by exit status, whether the arguments can be answered
        #[arg(long)]
        plan: bool,
        /// The tool's own arguments
        #[arg(last = true)]
        args: Vec<String>,
    },

    /// Index Confluence pages into the document graph (fetch, parse, chunk, embed)
    IndexConfluence {
        /// Confluence base URL (e.g. https://confluence.example.com)
        #[arg(long)]
        base_url: String,
        /// Confluence space key to index
        #[arg(long)]
        space: String,
        /// Specific page IDs to index (comma-separated). If omitted, indexes entire space.
        #[arg(long, value_delimiter = ',')]
        page_ids: Option<Vec<String>>,
        /// Personal Access Token for authentication
        #[arg(long, env = "CONFLUENCE_PAT")]
        pat: Option<String>,
        /// Email for basic auth (used with --api-token)
        #[arg(long, env = "CONFLUENCE_EMAIL")]
        email: Option<String>,
        /// API token for basic auth (used with --email)
        #[arg(long, env = "CONFLUENCE_API_TOKEN")]
        api_token: Option<String>,
        /// Follow links found in pages and crawl linked pages
        #[arg(long)]
        follow_links: bool,
        /// Max depth when following links (default: 1)
        #[arg(long, default_value = "1")]
        follow_depth: usize,
        /// Max total pages to crawl (default: 100)
        #[arg(long, default_value = "100")]
        max_pages: usize,
    },

    /// Parse package manifests and index dependencies into the graph
    IndexManifests,

    /// List all external dependencies discovered from manifests
    #[command(alias = "deps")]
    Dependencies {
        /// Filter by ecosystem (npm, cargo, pip, maven, gem, nuget, go, composer, pub)
        #[arg(short, long)]
        ecosystem: Option<String>,
    },

    /// Find every reference location for a symbol (for safe rename/refactor)
    #[command(alias = "refs")]
    FindRefs {
        /// Symbol ID (e.g. "auth.py::authenticate")
        symbol: String,
    },

    /// Show the public API surface: all public symbols and HTTP routes
    #[command(alias = "api")]
    ApiSurface {
        /// Optional file filter
        #[arg(short, long)]
        file: Option<String>,
    },

    /// Show file-level import dependencies (what this file imports and what imports it)
    FileDeps {
        /// Relative file path (e.g. "src/auth.py")
        file: String,
    },

    /// Show full type inheritance hierarchy for a class or interface
    #[command(alias = "hierarchy")]
    TypeHierarchy {
        /// Symbol ID of the class or interface
        symbol: String,
        /// Max hierarchy depth
        #[arg(short, long, default_value = "5")]
        depth: u32,
    },

    /// Show test coverage: which symbols have tests and which don't
    #[command(alias = "coverage")]
    TestCoverage {
        /// Optional file filter
        #[arg(short, long)]
        file: Option<String>,
    },

    /// Scan for security vulnerabilities (SQL injection, hardcoded secrets, eval, pickle, weak crypto, etc.)
    #[command(alias = "sec")]
    Security {
        /// Filter by severity: CRITICAL, HIGH, MEDIUM, LOW
        #[arg(short, long)]
        severity: Option<String>,
        /// Filter by category: SqlInjection, HardcodedSecret, WeakCrypto, etc.
        #[arg(short, long)]
        category: Option<String>,
    },

    /// Show cyclomatic complexity for all functions/methods
    #[command(alias = "cx")]
    Complexity {
        /// Flag symbols at or above this threshold (default: 10)
        #[arg(short, long, default_value = "10")]
        threshold: u32,
        /// Optional file filter
        #[arg(short, long)]
        file: Option<String>,
    },

    /// Detect near-duplicate functions by comparing their bodies
    Clones {
        /// Similarity threshold (0.0-1.0, default 0.92)
        #[arg(short, long, default_value = "0.92")]
        threshold: f64,
        /// Max clone pairs to return
        #[arg(short, long, default_value = "20")]
        limit: usize,
    },

    /// Detect cross-cutting concerns from annotations/decorators
    #[command(alias = "xcut")]
    Concerns {
        /// Filter: Authorization, Validation, Caching, Transaction, etc.
        #[arg(short, long)]
        kind: Option<String>,
    },

    /// Detect config-driven conditional resolution (@Profile, process.env, etc.)
    #[command(alias = "config")]
    ConfigBindings {
        /// Filter: Profile, Qualifier, Environment, etc.
        #[arg(short, long)]
        kind: Option<String>,
        /// Filter by profile name
        #[arg(short, long)]
        profile: Option<String>,
    },

    /// Symbol-level diff between two git refs (added/removed/signature-changed/moved symbols)
    #[command(alias = "sdiff")]
    SemanticDiff {
        /// Old git ref
        #[arg(long, default_value = "HEAD~1")]
        old: String,
        /// New git ref
        #[arg(long, default_value = "HEAD")]
        new: String,
    },

    /// Generate a Mermaid sequence diagram from the call graph rooted at a symbol
    #[command(alias = "seq")]
    Sequence {
        /// Symbol ID (e.g. "src/main.rs::main")
        symbol_id: String,
        /// Max call depth to traverse
        #[arg(short, long, default_value = "3")]
        depth: u32,
    },

    /// Analyze code for refactoring opportunities
    Refactor {
        /// File path or symbol name to analyze (default: whole project)
        #[arg(short, long)]
        target: Option<String>,
        /// Focus area: all, complexity, duplication, coupling, size
        #[arg(short, long, default_value = "all")]
        focus: String,
        /// Max recommendations
        #[arg(short, long, default_value = "10")]
        limit: usize,
    },

    /// Detect reflection/dynamic invocation sites
    Reflection {
        /// Filter: ClassForName, ServiceLoader, Getattr, etc.
        #[arg(short, long)]
        mechanism: Option<String>,
    },

    /// Taint analysis: trace data from sources to sinks
    Taint {
        /// Filter: SqlInjection, CommandInjection, XssRisk, PathTraversal, etc.
        #[arg(short, long)]
        category: Option<String>,
        /// Include sanitized flows
        #[arg(long)]
        show_sanitized: bool,
        /// Run inter-procedural analysis (follows call chains)
        #[arg(long)]
        inter: bool,
        /// Max call chain depth for inter-procedural (default: 5)
        #[arg(short, long, default_value = "5")]
        depth: u32,
    },

    /// Detect dynamic URL construction in HTTP clients
    DynamicUrls,

    /// Multi-layer path traversal detection
    PathTraversal {
        /// Max call chain depth (default: 5)
        #[arg(short, long, default_value = "5")]
        depth: u32,
    },

    /// Run CI checks (security, complexity, dead-code) against configurable thresholds
    #[command(alias = "ci")]
    Check {
        /// Path to check config TOML (default: .infigraph/check.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Output results as JSON
        #[arg(long)]
        json: bool,
        /// Comma-separated list of checks to run: security,complexity,dead-code (default: all)
        #[arg(long = "check")]
        checks: Option<String>,
    },

    /// PR review: changed symbols + blast radius + affected tests + API changes + security
    #[command(alias = "pr")]
    Review {
        /// Git ref to diff against (default: HEAD~1)
        #[arg(long, default_value = "HEAD~1")]
        base: String,
        /// Max blast-radius results per symbol
        #[arg(long, default_value = "1000")]
        limit: usize,
        /// Output as JSON instead of Markdown
        #[arg(long)]
        json: bool,
        /// Enable LLM-augmented review via Claude API (requires ANTHROPIC_API_KEY)
        #[arg(long)]
        llm: bool,
        /// Print the LLM prompt without calling the API
        #[arg(long)]
        dry_run: bool,
        /// PR context/intent (e.g. "bug fix for auth timeout", "refactor payment module")
        #[arg(long)]
        context: Option<String>,
        /// Cross-repo review: use a group name for blast radius across repos
        #[arg(long)]
        group: Option<String>,
    },

    /// Scan dependencies for known vulnerabilities via the OSV database
    #[command(alias = "vuln")]
    Vulns {
        /// Minimum severity to show: CRITICAL, HIGH, MEDIUM, LOW (default: all)
        #[arg(short, long)]
        severity: Option<String>,
        /// Filter by ecosystem (npm, cargo, pip, maven, gem, nuget, go, composer, pub)
        #[arg(short, long)]
        ecosystem: Option<String>,
        /// Output results as JSON
        #[arg(long)]
        json: bool,
    },

    /// Clear all learned resolution patterns (from SCIP corrections)
    Forget,

    /// Detect cross-language boundaries (FFI, JNI, gRPC, etc.)
    #[command(alias = "ffi")]
    Bridges {
        /// Filter by kind: FFI, JNI, CGO, GRPC, P_INVOKE, CTYPES, WASM, COM
        #[arg(short, long)]
        kind: Option<String>,
    },

    /// Promote BRIDGE_TO edges to CALLS edges where both endpoints are resolved symbols
    #[command(alias = "promote-bridges")]
    BridgesPromote,

    /// Detect design patterns (Factory, Singleton, Observer, Strategy, Decorator)
    #[command(alias = "patterns")]
    DetectPatterns {
        /// Filter by pattern type (factory, singleton, observer, strategy, decorator)
        #[arg(short, long)]
        pattern: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Capture quality baseline or compare against stored baseline
    #[command(alias = "bq")]
    BenchQuality {
        /// Save current metrics as the new baseline
        #[arg(long)]
        save: bool,
    },

    /// Background SCIP enrichment (spawned by index)
    #[command(hide = true)]
    ScipEnrich {
        /// Comma-separated detected languages
        languages: String,
        /// Re-stamp the growth-ratio baseline once enrichment finishes.
        /// Set only when this enrichment follows a full reindex: the
        /// baseline `index --full` stamps captures the graph before
        /// enrichment has added its (legitimate) share of it.
        #[arg(long, default_value_t = false)]
        restamp_baseline: bool,
    },

    /// Print this binary's build hash and exit (dev/internal use — lets a
    /// running daemon detect it's stale relative to whatever binary is
    /// currently on disk, since its own in-process build_hash() is a
    /// compile-time constant that can't observe a rebuild that happened
    /// after it started).
    #[command(hide = true)]
    PrintBuildHash,

    /// Remove cached SCIP runtime binaries (Node.js, JRE, .NET SDK, Dart SDK, PHP)
    CleanRuntimes,

    /// Symbol-level commit history (which functions were added/removed/modified per commit)
    #[command(alias = "git")]
    GitSummary {
        /// Number of recent commits to analyze
        #[arg(short, long, default_value = "10")]
        commits: usize,
        /// Filter by commit author
        #[arg(short, long)]
        author: Option<String>,
        /// Filter by file path
        #[arg(short, long)]
        file: Option<String>,
    },

    /// List indexed files (optionally filtered by glob pattern)
    Files {
        /// Glob pattern (e.g. "*.rs", "src/**/*.py")
        #[arg(short, long)]
        glob: Option<String>,
    },

    /// Generate focused test context for a file (symbols, callers, coverage)
    TestContext {
        /// File to generate test context for
        #[arg(short, long)]
        file: Option<String>,
        /// Max symbols to include
        #[arg(short, long, default_value = "20")]
        limit: usize,
    },

    /// Delete the project's .infigraph data and deregister from repo list
    Delete,

    /// Copy an existing project's .infigraph/ index into a new location (excludes locks, logs and restore pools; doesn't index)
    Clone {
        /// Source project root (must already have an indexed .infigraph/ directory)
        src: PathBuf,
        /// Destination project root
        dst: PathBuf,
    },

    /// Pipeline analysis (plugins, deps, impact, compliance, query)
    Pipeline {
        #[command(subcommand)]
        action: PipelineAction,
    },

    /// Git worktree lifecycle: bootstrap, teardown, and reconcile registry+index state
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },

    /// LM2 adaptive context: ranked code + sessions + skeleton in one query
    #[command(alias = "mc")]
    MemoryContext {
        /// Natural language query
        query: String,
        /// Anchor file (boosts nearby symbols)
        #[arg(short, long)]
        file: Option<String>,
        /// Depth tier: auto, L1, L2, L3
        #[arg(short, long, default_value = "auto")]
        depth: String,
        /// Sources to include: code,sessions,skeleton
        #[arg(short, long, default_value = "code,sessions,skeleton")]
        sources: String,
        /// Max code results
        #[arg(short = 'n', long, default_value = "10")]
        limit: usize,
    },

    /// Consolidate similar sessions + build symbol clusters + purge expired
    #[command(alias = "consolidate")]
    ConsolidateMemory {
        /// Cosine similarity threshold for merging (0.0-1.0)
        #[arg(short, long, default_value = "0.7")]
        threshold: f64,
        /// Also merge records written by different sessions
        #[arg(long)]
        cross_owner: bool,
    },

    /// Delete sessions older than N days
    PurgeSessions {
        /// Delete sessions older than this many days
        #[arg(short, long, default_value = "30")]
        days: u32,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum WatchCliAction {
    /// Persist: enable this watch activity (survives restarts/reindex)
    Enable,
    /// Persist: disable this watch activity
    Disable,
    /// One-shot: start this watch activity now
    Start,
    /// One-shot: stop this watch activity now
    Stop,
    /// One-shot: stop then start
    Restart,
}

#[derive(Subcommand)]
pub(crate) enum GroupAction {
    /// Create a new repository group
    Create {
        name: String,
        /// Organization scope (prevents group name collisions). Defaults to INFIGRAPH_ORG env var.
        #[arg(long)]
        org: Option<String>,
    },
    /// Add a repository to a group
    Add {
        group: String,
        /// Name to register this repo as
        repo: String,
    },
    /// Remove a repository from a group
    Remove { group: String, repo: String },
    /// List all groups and their repos
    List,
    /// Index (or reindex) all repos in a group
    Index {
        group: String,
        /// Clean .infigraph and rebuild from scratch
        #[arg(long)]
        full: bool,
    },
    /// Build (or rebuild) the combined graph for a group
    Combined { group: String },
    /// Build (or rebuild) the physical combined document store for a group
    CombinedDocs { group: String },
    /// Extract and sync contracts across repos in a group
    Sync { group: String },
    /// Show contracts discovered in a group
    Contracts { group: String },
    /// Detect cross-service HTTP dependencies within a group
    Deps { group: String },
    /// Link cross-service dependencies as CALLS_SERVICE edges in caller graphs
    Link { group: String },
    /// Render a repo-overview HTML graph: one node per group repo, edges =
    /// aggregated cross-repo CALLS_SERVICE calls
    Visualize { group: String },
    /// Run a Cypher query across all repos in a group
    Query {
        group: String,
        cypher: String,
        /// Query the combined graph instead of individual repos
        #[arg(long)]
        combined: bool,
    },
    /// Full rebuild: index → sync → link → combined (all steps in one command)
    Build {
        group: String,
        /// Force full reindex (wipe .infigraph/ per repo)
        #[arg(long)]
        full: bool,
    },
    /// Hybrid BM25+vector search across the combined graph
    Search {
        group: String,
        /// Search query
        query: String,
        /// Max results
        #[arg(short, long, default_value = "20")]
        limit: usize,
        /// BM25/vector blend (0.0 = pure BM25, 1.0 = pure vector)
        #[arg(short, long, default_value = "0.3")]
        alpha: f32,
        /// Deep mode: enrich results with cross-repo graph context for LLM reasoning
        #[arg(long)]
        deep: bool,
    },
    /// Hybrid BM25+vector search across the combined document store
    SearchDocs {
        group: String,
        /// Document search query
        query: String,
        /// Max results
        #[arg(short, long, default_value = "10")]
        limit: usize,
        /// BM25/vector blend (0.0 = pure BM25, 1.0 = pure vector)
        #[arg(short, long, default_value = "0.5")]
        alpha: f32,
    },
    /// Watch all repos in a group for changes, auto-reindex and rebuild combined graph
    Watch {
        group: String,
        /// Debounce interval in milliseconds
        #[arg(short, long, default_value = "500")]
        debounce: u64,
    },
}

#[derive(Subcommand)]
pub(crate) enum PipelineAction {
    /// List discovered pipeline plugins
    Plugins,
    /// Show pipeline dependency graph
    Deps,
    /// Impact analysis: what pipelines are affected by changing a table
    Impact {
        /// Table name to analyze
        table: String,
        /// Max traversal depth
        #[arg(short, long, default_value = "5")]
        depth: u32,
    },
    /// Check pipeline compliance against a plugin's schema
    Compliance {
        /// Scope to check (e.g. "production")
        scope: String,
        /// Plugin ID to check against
        plugin_id: String,
    },
    /// Query pipeline metadata by plugin field value
    Query {
        /// Plugin ID
        plugin_id: String,
        /// Field to match
        field: String,
        /// Value to match
        value: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum WorktreeAction {
    /// Bootstrap a newly created worktree: clone the main worktree's index, then incrementally reindex
    Init {
        /// Path to the new worktree
        path: PathBuf,
    },
    /// Clean up a removed worktree: stop its watcher, evict its registry entry (never deletes .infigraph/)
    Teardown {
        /// Path to the removed worktree
        path: PathBuf,
    },
    /// Reconcile the registry against live git worktrees: evict removed worktrees, report unindexed ones
    Reconcile {
        /// Sweep every registered project's repo instead of just the current one
        #[arg(long)]
        global: bool,
    },
    /// Reclaim the graphs and build directories of worktrees (dry run unless --apply)
    ///
    /// A worktree is finished when git says so -- clean, on a branch contained in
    /// another ref (or detached at a reachable commit), not locked -- and nothing
    /// holds it. Only derived files in .infigraph/ are removed; config.toml,
    /// sessions/ and anything unlisted stay.
    /// A brand-new worktree on a fresh branch with no commits of its own counts as
    /// finished (its branch is contained in its base); only its derived files go.
    ///
    /// Name trees to clean only those (any path inside each; the rest are left
    /// out of the list). --unfinished also takes trees with uncommitted changes or
    /// unmerged commits: from them the same derived data goes (the graph, a
    /// git-ignored target/, with --deps a git-ignored node_modules/), never a source
    /// file, tracked or not, and never their restore points. A tree some process or
    /// lock holds, a locked one, the main one and the current directory are always
    /// skipped, and a named tree that is skipped is shown with its reason. Dry run
    /// is the default; --apply re-checks each tree right before it deletes.
    Clean {
        /// Trees to clean: any path inside each. Default: every worktree of the repo
        #[arg(value_name = "PATH")]
        paths: Vec<std::path::PathBuf>,
        /// Look at every registered project's repo instead of just the current one
        #[arg(long)]
        global: bool,
        /// Delete. Without it, print what would go and change nothing
        #[arg(long)]
        apply: bool,
        /// Also take trees with uncommitted changes or unmerged commits (derived data only)
        #[arg(long)]
        unfinished: bool,
        /// Also remove node_modules/ (git-ignored ones only)
        #[arg(long)]
        deps: bool,
        /// Also remove the document index and its sidecars
        #[arg(long)]
        docs: bool,
        /// Also remove snapshots and quarantined or retired graphs (never from an unfinished tree)
        #[arg(long)]
        restore_points: bool,
    },
}

/// Whether `command` should trigger the pre-dispatch background-watcher
/// auto-start (`index::ensure_watcher_running`).
///
/// Allow-list, not deny-list: auto-watch exists to keep the graph fresh
/// after source content changes, so only commands that actually ingest
/// source/content into this project's graph warrant it. A read-only
/// command (search, stats, callers, query, ...) has no reason to spawn a
/// background watcher as a side effect -- doing so is what caused
/// long-lived orphaned daemons to accumulate under
/// `INFIGRAPH_BACKEND=daemon` (one per invocation against a project, never
/// reaped when the project goes away). `Commands::Group { .. }` is
/// deliberately excluded here: `cmd_group`'s own `GroupAction::Index`
/// already calls `ensure_watcher_running` per member repo after indexing
/// each one, which is the precise case that matters -- this gate would
/// only ever apply to the CLI invocation's own `root`, which is usually
/// irrelevant for a `group` command acting on other registered repos by
/// name. `ScipEnrich` is excluded too: it's a hidden internal command
/// `cmd_index` itself spawns as a background subprocess, so the parent
/// `index` invocation has already triggered auto-watch.
pub(crate) fn should_auto_watch(command: &Commands, root: &Path) -> bool {
    if !infigraph_core::watch::config::watch_enabled_at(root, "watch") {
        return false;
    }
    // A graph worktrees share is watched by the repository's one daemon,
    // which a process that routes through it has started already. A process
    // that opens the shared graph itself starts none: the daemon would hold
    // the file this process writes.
    if infigraph_core::place::StorePlace::of(root).is_shared()
        && !infigraph_core::daemon_backend_selected()
    {
        return false;
    }
    matches!(
        command,
        Commands::Index { .. }
            | Commands::Rebuild { .. }
            | Commands::IndexDocs
            | Commands::ReindexDocs
            | Commands::IndexConfluence { .. }
            | Commands::IndexManifests
            | Commands::ScipImport { .. }
    )
}

/// When the auto-watch starts for a command `should_auto_watch` allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoWatch {
    /// Before the command: its writes go through the daemon, which is the
    /// watcher, so the daemon has to be up first.
    Before,
    /// After the command succeeds. Under the local backend the command is the
    /// graph's writer and opens it in-process; a watcher started ahead of it
    /// takes the graph's lock first, and the command then fails to open it.
    After,
}

/// The one decision for when the auto-watch runs, for every command it
/// applies to: the daemon backend starts it first, the local backend after.
pub(crate) fn auto_watch_timing(command: &Commands, root: &Path) -> Option<AutoWatch> {
    if !should_auto_watch(command, root) {
        return None;
    }
    Some(if infigraph_core::daemon_backend_selected() {
        AutoWatch::Before
    } else {
        AutoWatch::After
    })
}

/// See `Commands::PrintBuildHash`'s doc comment for why this exists.
fn cmd_print_build_hash() {
    if let Ok(path) = std::env::var("INFIGRAPH_TEST_BUILD_HASH_OVERRIDE_FILE") {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            println!("{}", contents.trim());
            return;
        }
    }
    println!("{}", infigraph_core::build_hash());
}

fn main() -> Result<()> {
    // A probe child must answer before anything else initialises: it exists
    // only to find out whether one graph file opens, out of process, so a
    // damaged image cannot take a real daemon down with it.
    if infigraph_core::probe::run_if_probe_child() {
        return Ok(());
    }
    infigraph_core::scip_switch::set_language_names(infigraph_languages::language_names);

    // A pre-edit hook runs on every Markdown edit: answer at once, with no
    // update check, no settings validation and no worker thread.
    if std::env::args().nth(1).as_deref() == Some("doc-guard") {
        cmd_doc_guard();
        return Ok(());
    }
    // The enforcement hook asks, for every repo-wide grep, whether it can be
    // answered here, and the grep it rewrites is one an agent waits on: the
    // same early answer, and no store or daemon either way.
    if std::env::args().nth(1).as_deref() == Some("grep") {
        std::process::exit(cmd_grep(std::env::args().skip(2).collect()));
    }

    let cli = Cli::parse();
    // The daemon's stderr is `daemon.log`, and the detached `scip-enrich` child's is `scip-enrich.log`: a
    // failed write to either must not end the process (std's `eprintln!` panics on one). A person running
    // `scip-enrich` by hand has a terminal on stderr and keeps std's behaviour. Before any thread that can
    // print, which is why the update check starts after this.
    let background = {
        use std::io::IsTerminal as _;
        let detached_enrichment =
            matches!(cli.command, Commands::ScipEnrich { .. }) && !std::io::stderr().is_terminal();
        matches!(cli.command, Commands::Daemon { .. }) || detached_enrichment
    };
    if background {
        infigraph_core::proclog::keep_running_on_stderr_failure();
    }
    let update_handle = install::check_for_update_background();
    // The daemon and a detached `scip-enrich` work in the background of a
    // shared machine, so they take a bounded share of its cores; every other
    // command is one a person waits on and keeps them all, unless a server
    // started it (`pools::start_for_client`). Before any pool or `Database` exists. (Also
    // sets the 32MB stacks ANTLR's deep recursion needs: rayon's default 2MB
    // overflows, Windows' 1MB main-thread stack too.)
    infigraph_core::pools::set_role(if background {
        infigraph_core::pools::Role::Background
    } else {
        infigraph_core::pools::command_role()
    });
    infigraph_core::pools::init_global_rayon();
    // Resolve to the project that owns the cwd, not the cwd itself. Taking
    // the cwd verbatim is what created a separate store, daemon and socket
    // for every subdirectory anyone ever ran a command from.
    let root_given = cli.root.is_some();
    let root = cli.root.unwrap_or_else(|| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        infigraph_core::project::resolve_project_root(&cwd)
    });
    // #74/#199: refuse a bad setting before any work -- except doctor,
    // whose job is to report exactly that, and install/update/uninstall,
    // which never open a store and are how a user gets a fixed build.
    if !matches!(
        cli.command,
        Commands::Doctor { .. } | Commands::Install { .. } | Commands::Update | Commands::Uninstall
    ) {
        infigraph_core::check_settings_at_startup(&root)?;
    }

    let auto_watch = auto_watch_timing(&cli.command, &root);
    // A watcher that starts after a first index would watch a graph nobody
    // asked to watch yet: only a project that had a store before this command
    // gets the after-run start (the same rule `ensure_daemon_running` applies).
    let indexed_before = root.join(".infigraph").exists();

    let result = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            if auto_watch == Some(AutoWatch::Before) {
                index::ensure_watcher_running(&root);
            }
            let result = run(cli.command, &root, root_given);
            // Not after a failed command: a failure leaves nothing to watch.
            if auto_watch == Some(AutoWatch::After) && result.is_ok() && indexed_before {
                index::ensure_watcher_running(&root);
            }
            result
        })
        .expect("failed to spawn main worker thread")
        .join()
        .expect("main worker thread panicked");

    install::print_update_hint(update_handle);

    result
}

fn run(command: Commands, root: &Path, root_given: bool) -> Result<()> {
    match command {
        Commands::Init { group, quick, yes } => cmd_init(root, group.as_deref(), quick, yes),
        Commands::Index { full, no_embed } => cmd_index(root, full, no_embed),
        // `rebuild` *is* a full index -- one implementation, two spellings.
        Commands::Rebuild { no_embed } => cmd_index(root, true, no_embed),
        // The baseline step `rebuild` performs, on its own.
        Commands::RestampBaseline => {
            index::restamp_growth_baseline(root);
            println!(
                "Growth-guard baseline re-recorded from the current graph ({}).",
                infigraph_core::place::store_dir(root)
                    .join(infigraph_core::graph::names::HEALTH)
                    .display()
            );
            Ok(())
        }
        Commands::Stats => cmd_stats(root),
        Commands::Restore { id, yes } => cmd_restore(root, id.as_deref(), yes),
        Commands::Doctor {
            global,
            verbose,
            docs_sync,
            missing_symbols,
            json,
        } => cmd_doctor(root, global, verbose, docs_sync, missing_symbols, json),
        Commands::Gc {
            dry_run,
            stale_days,
        } => cmd_gc(root, dry_run, stale_days),
        Commands::Verify { verbose } => cmd_verify(root, verbose),
        Commands::Ps => cmd_ps(root),
        Commands::Kill { pid, force } => cmd_kill(root, pid, force),
        Commands::Languages => cmd_languages(Some(root)),
        Commands::Symbols { file } => cmd_symbols(root, &file),
        Commands::Skeleton { file } => cmd_skeleton(root, &file),
        Commands::Ingest {
            schema,
            data_file,
            source,
        } => cmd_ingest(
            root,
            schema.as_deref(),
            data_file.as_deref(),
            source.as_deref(),
        ),
        Commands::Query { cypher } => cmd_query(root, &cypher),
        Commands::Search {
            query,
            limit,
            alpha,
        } => cmd_search(root, &query, limit, alpha),
        Commands::Callers { symbol, depth } => cmd_callers(root, &symbol, depth),
        Commands::Callees { symbol, depth } => cmd_callees(root, &symbol, depth),
        Commands::DeadCode { path_prefix } => cmd_dead_code(root, path_prefix.as_deref()),
        Commands::Impact { symbol, depth } => cmd_impact(root, &symbol, depth),
        Commands::Install { force, dry_run } => cmd_install(force, dry_run),
        Commands::Uninstall => cmd_uninstall(),
        Commands::Bench { n } => {
            let registry = bundled_registry()?;
            let mut prism = CodeIndex::open(root, registry)?;
            prism.init()?;
            let store = prism.store().context("not initialized")?;
            store.test_parquet_quality()?;
            store.benchmark_bulk_write(n)
        }
        Commands::BenchParquet => {
            let registry = bundled_registry()?;
            let mut prism = CodeIndex::open(root, registry)?;
            prism.init()?;
            let store = prism.store().context("not initialized")?;
            store.benchmark_parquet_vs_csv()
        }
        Commands::Update => cmd_update(),
        Commands::Group { action } => cmd_group(root, action),
        Commands::Repos => cmd_repos(),
        Commands::SearchCode {
            pattern,
            file_pattern,
            limit,
        } => cmd_search_code(root, &pattern, file_pattern.as_deref(), limit),
        Commands::Snippet { symbol_id } => cmd_snippet(root, &symbol_id),
        Commands::Architecture => cmd_architecture(root),
        Commands::DetectChanges { base, depth } => cmd_detect_changes(root, &base, depth),
        Commands::Cluster => cmd_cluster(root),
        Commands::Export { format, output } => cmd_export(root, &format, output),
        Commands::Visualize => cmd_visualize(root),
        Commands::VisualizeSymbol { symbol_id, depth } => {
            cmd_visualize_symbol(root, &symbol_id, depth)
        }
        Commands::Routes => cmd_routes(root),
        Commands::ScipImport { index } => cmd_scip_import(root, &index),
        Commands::Daemon { debounce } => cmd_daemon(root, debounce),
        Commands::WatchStop => cmd_watch_stop(root),
        Commands::WatchStatus => cmd_watch_status(root),
        Commands::DaemonStop { wait } => cmd_daemon_stop(root, wait),
        Commands::DaemonRestart => cmd_daemon_restart(root),
        Commands::Watch { action } => cmd_watch_control(
            root,
            infigraph_core::daemon_protocol::WatchRole::Code,
            action,
        ),
        Commands::WatchDocs { action } => cmd_watch_control(
            root,
            infigraph_core::daemon_protocol::WatchRole::Docs,
            action,
        ),
        Commands::IndexDocs => cmd_index_docs(root),
        Commands::ReindexDocs => cmd_reindex_docs(root),
        Commands::CleanDocs => cmd_clean_docs(root),
        Commands::SearchDocs { query, limit } => cmd_search_docs(root, &query, limit),
        Commands::StaleDocs {
            path_prefix,
            symbol,
            limit,
        } => cmd_stale_docs(root, path_prefix.as_deref(), symbol, limit),
        Commands::MissingDocs {
            path_prefix,
            base,
            include_changed,
            visibility,
            min_lines,
            limit,
        } => cmd_missing_docs(
            root,
            path_prefix.as_deref(),
            base,
            include_changed,
            visibility.as_deref(),
            min_lines,
            limit,
        ),
        Commands::DocEntry { op, apply } => cmd_doc_entry(root, root_given, op, apply),
        Commands::DocGuard => {
            cmd_doc_guard();
            Ok(())
        }
        // Reached only when global options precede `grep`; `main` answers
        // the usual form before anything is parsed.
        Commands::Grep { like, plan, args } => std::process::exit(grep(&like, plan, &args)),
        Commands::IndexConfluence {
            base_url,
            space,
            page_ids,
            pat,
            email,
            api_token,
            follow_links,
            follow_depth,
            max_pages,
        } => cmd_index_confluence(
            root,
            &base_url,
            &space,
            page_ids,
            pat,
            email,
            api_token,
            follow_links,
            follow_depth,
            max_pages,
        ),
        Commands::IndexManifests => cmd_index_manifests(root),
        Commands::Dependencies { ecosystem } => cmd_dependencies(root, ecosystem.as_deref()),
        Commands::FindRefs { symbol } => cmd_find_refs(root, &symbol),
        Commands::ApiSurface { file } => cmd_api_surface(root, file.as_deref()),
        Commands::FileDeps { file } => cmd_file_deps(root, &file),
        Commands::TypeHierarchy { symbol, depth } => cmd_type_hierarchy(root, &symbol, depth),
        Commands::TestCoverage { file } => cmd_test_coverage(root, file.as_deref()),
        Commands::Security { severity, category } => {
            cmd_security(root, severity.as_deref(), category.as_deref())
        }
        Commands::Complexity { threshold, file } => {
            cmd_complexity(root, threshold, file.as_deref())
        }
        Commands::Clones { threshold, limit } => cmd_clones(root, threshold, limit),
        Commands::Concerns { kind } => cmd_concerns(root, kind.as_deref()),
        Commands::ConfigBindings { kind, profile } => {
            cmd_config_bindings(root, kind.as_deref(), profile.as_deref())
        }
        Commands::SemanticDiff { old, new } => cmd_semantic_diff(root, &old, &new),
        Commands::Sequence { symbol_id, depth } => cmd_sequence(root, &symbol_id, depth),
        Commands::Refactor {
            target,
            focus,
            limit,
        } => cmd_refactor(root, target.as_deref(), &focus, limit),
        Commands::Reflection { mechanism } => cmd_reflection(root, mechanism.as_deref()),
        Commands::Taint {
            category,
            show_sanitized,
            inter,
            depth,
        } => cmd_taint(root, category.as_deref(), show_sanitized, inter, depth),
        Commands::DynamicUrls => cmd_dynamic_urls(root),
        Commands::PathTraversal { depth } => cmd_path_traversal(root, depth),
        Commands::Check {
            config,
            json,
            checks,
        } => {
            let any_failed = cmd_check(root, config.as_deref(), json, checks.as_deref())?;
            if any_failed {
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Review {
            base,
            limit,
            json,
            llm,
            dry_run,
            context,
            group,
        } => cmd_review(
            root,
            &base,
            limit,
            json,
            llm,
            dry_run,
            context.as_deref(),
            group.as_deref(),
        ),
        Commands::Vulns {
            severity,
            ecosystem,
            json,
        } => cmd_vulns(root, severity.as_deref(), ecosystem.as_deref(), json),
        Commands::Forget => cmd_forget(root),
        Commands::Bridges { kind } => cmd_bridges(root, kind.as_deref()),
        Commands::BridgesPromote => cmd_bridges_promote(root),
        Commands::DetectPatterns { pattern, json } => {
            cmd_detect_patterns(root, pattern.as_deref(), json)
        }
        Commands::ScipEnrich {
            languages,
            restamp_baseline,
        } => {
            let detected = index::parse_languages_arg(&languages);
            index::cmd_scip_enrich(root, &detected, restamp_baseline);
            Ok(())
        }
        Commands::PrintBuildHash => {
            cmd_print_build_hash();
            Ok(())
        }
        Commands::CleanRuntimes => {
            scip_download::clean_runtimes();
            println!("All cached SCIP runtimes removed.");
            Ok(())
        }
        Commands::BenchQuality { save } => {
            let registry = bundled_registry()?;
            let mut prism = infigraph_core::CodeIndex::open(root, registry)?;
            prism.init()?;
            let backend = prism
                .backend()
                .context("graph not initialized -- run 'infigraph index' first")?;

            let current = infigraph_core::bench::QualityMetrics::capture(root, backend)?;

            if save {
                infigraph_core::bench::save_baseline(root, &current)?;
                println!("Baseline saved to .infigraph/quality_baseline.json");
                println!("{}", current.format());
            } else {
                match infigraph_core::bench::load_baseline(root) {
                    Some(baseline) => {
                        let results = infigraph_core::bench::compare(&baseline.metrics, &current);
                        print!("{}", infigraph_core::bench::format_comparison(&results));
                        let regressions = results.iter().filter(|r| r.regression).count();
                        if regressions > 0 {
                            println!("\n  {} regression(s) detected!", regressions);
                            std::process::exit(1);
                        } else {
                            println!("\n  No regressions detected.");
                        }
                    }
                    None => {
                        println!("No baseline found. Run with --save to create one:");
                        println!("  infigraph bench-quality --save");
                        println!("{}", current.format());
                    }
                }
            }
            Ok(())
        }
        Commands::GitSummary {
            commits,
            author,
            file,
        } => cmd_git_summary(root, commits, author.as_deref(), file.as_deref()),
        Commands::Files { glob } => cmd_list_files(root, glob.as_deref()),
        Commands::TestContext { file, limit } => {
            cmd_generate_test_context(root, file.as_deref(), limit)
        }
        Commands::Delete => cmd_delete_project(root),
        Commands::Clone { src, dst } => clone_commands::cmd_clone(&src, &dst),
        Commands::MemoryContext {
            query,
            file,
            depth,
            sources,
            limit,
        } => cmd_memory_context(root, &query, file.as_deref(), &depth, &sources, limit),
        Commands::ConsolidateMemory {
            threshold,
            cross_owner,
        } => cmd_consolidate_memory(root, threshold, cross_owner),
        Commands::PurgeSessions { days } => cmd_purge_sessions(root, days),
        Commands::Pipeline { action } => match action {
            PipelineAction::Plugins => cmd_pipeline_plugins(root),
            PipelineAction::Deps => cmd_pipeline_deps(root),
            PipelineAction::Impact { table, depth } => cmd_pipeline_impact(root, &table, depth),
            PipelineAction::Compliance { scope, plugin_id } => {
                cmd_pipeline_compliance(root, &scope, &plugin_id)
            }
            PipelineAction::Query {
                plugin_id,
                field,
                value,
            } => cmd_pipeline_query(root, &plugin_id, &field, &value),
        },
        Commands::Worktree { action } => match action {
            WorktreeAction::Init { path } => worktree_commands::cmd_worktree_init(&path),
            WorktreeAction::Teardown { path } => worktree_commands::cmd_worktree_teardown(&path),
            WorktreeAction::Reconcile { global } => {
                worktree_commands::cmd_worktree_reconcile(global)
            }
            WorktreeAction::Clean {
                paths,
                global,
                apply,
                unfinished,
                deps,
                docs,
                restore_points,
            } => worktree_commands::cmd_worktree_clean(
                global,
                apply,
                infigraph_core::worktree_clean::Options {
                    deps,
                    docs,
                    restore_points,
                    unfinished,
                    only: paths,
                },
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that mutate the process-global
    /// `INFIGRAPH_WATCH_ENABLED` env var -- `should_auto_watch` now reads it
    /// on every call, so even tests that never set it themselves must
    /// coordinate with the one that does.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// #154: `index --full` reads as "index, but more thorough". What it
    /// does is build a brand-new graph at a scratch path, snapshot the old
    /// one, swap, and re-record the growth baseline -- a rebuild. It is
    /// also the *repair* for a wedged or bloated graph, and nothing in the
    /// name leads anyone there. sittir hit exactly that: the growth breaker
    /// refused every write and the remediation it printed named a flag on
    /// an unrelated-sounding command.
    #[test]
    fn rebuild_is_the_primary_spelling_and_index_full_still_works() {
        use clap::Parser;

        let rebuild = Cli::try_parse_from(["infigraph", "rebuild"]).unwrap();
        assert!(
            matches!(rebuild.command, Commands::Rebuild { no_embed: false }),
            "`rebuild` must be a command in its own right"
        );

        // The old spelling keeps working -- hidden, not removed. Scripts and
        // muscle memory outlive a rename.
        let legacy = Cli::try_parse_from(["infigraph", "index", "--full"]).unwrap();
        assert!(matches!(
            legacy.command,
            Commands::Index {
                full: true,
                no_embed: false
            }
        ));
    }

    /// A rebuild ingests source exactly as `index` does, so it must not be
    /// left out of the auto-watch gate just because it is spelled
    /// differently.
    #[test]
    fn rebuild_auto_watches_like_index() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        assert!(should_auto_watch(
            &Commands::Rebuild { no_embed: false },
            tmp.path()
        ));
    }

    #[test]
    fn no_watcher_is_started_for_a_worktree_whose_graph_is_shared() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let git = std::process::Command::new("git")
            .current_dir(&root)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(git.success());
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        let index = Commands::Index {
            full: false,
            no_embed: false,
        };
        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
        assert!(should_auto_watch(&index, &root), "its own graph: watched");

        // A process that opens the shared graph itself starts no daemon
        // beside it.
        std::fs::write(
            root.join(".infigraph/config.toml"),
            "[graph]\nshared_worktrees = true\n",
        )
        .unwrap();
        assert!(!should_auto_watch(&index, &root));

        // One that routes through the repository's daemon is watched by it.
        std::env::set_var(infigraph_core::BACKEND_ENV, "daemon");
        let routed = should_auto_watch(&index, &root);
        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
        assert!(
            routed,
            "routed through the daemon that hosts the repository"
        );
    }

    #[test]
    fn should_auto_watch_allows_only_source_ingesting_commands() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(should_auto_watch(
            &Commands::Index {
                full: false,
                no_embed: false,
            },
            root
        ));
        assert!(should_auto_watch(&Commands::IndexDocs, root));
        assert!(should_auto_watch(&Commands::ReindexDocs, root));
        assert!(should_auto_watch(&Commands::IndexManifests, root));
        assert!(should_auto_watch(
            &Commands::ScipImport {
                index: PathBuf::from("index.scip"),
            },
            root
        ));
        assert!(should_auto_watch(
            &Commands::IndexConfluence {
                base_url: String::new(),
                space: String::new(),
                page_ids: None,
                pat: None,
                email: None,
                api_token: None,
                follow_links: false,
                follow_depth: 1,
                max_pages: 100,
            },
            root
        ));
    }

    #[test]
    fn should_auto_watch_excludes_read_only_and_management_commands() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // A representative sample, not exhaustive: read-only queries,
        // process/lifecycle management, and the two commands whose own
        // handlers already trigger watching more precisely than this
        // top-level gate could (see should_auto_watch's doc comment).
        assert!(!should_auto_watch(
            &Commands::Search {
                query: String::new(),
                limit: 10,
                alpha: 0.3,
            },
            root
        ));
        assert!(!should_auto_watch(&Commands::Stats, root));
        // Management, not indexing: it rewrites one number in
        // `graph.health.json` and reads no source, so starting a watcher
        // would be a pure side effect.
        assert!(!should_auto_watch(&Commands::RestampBaseline, root));
        assert!(!should_auto_watch(
            &Commands::Callers {
                symbol: String::new(),
                depth: 1,
            },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::Callees {
                symbol: String::new(),
                depth: 1,
            },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::DeadCode { path_prefix: None },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::Impact {
                symbol: String::new(),
                depth: 3,
            },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::Daemon { debounce: 500 },
            root
        ));
        assert!(!should_auto_watch(&Commands::WatchStop, root));
        assert!(!should_auto_watch(&Commands::WatchStatus, root));
        assert!(!should_auto_watch(
            &Commands::DaemonStop { wait: false },
            root
        ));
        assert!(!should_auto_watch(&Commands::DaemonRestart, root));
        assert!(!should_auto_watch(
            &Commands::Watch {
                action: WatchCliAction::Start,
            },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::WatchDocs {
                action: WatchCliAction::Start,
            },
            root
        ));
        assert!(!should_auto_watch(&Commands::Delete, root));
        assert!(!should_auto_watch(&Commands::Update, root));
        assert!(!should_auto_watch(
            &Commands::Init {
                group: None,
                quick: false,
                yes: false,
            },
            root
        ));
        assert!(!should_auto_watch(
            &Commands::ScipEnrich {
                languages: String::new(),
                restamp_baseline: false,
            },
            root
        ));
        // Group's own GroupAction::Index already calls
        // ensure_watcher_running per member repo -- this top-level gate
        // must stay out of the way regardless of which action is requested.
        assert!(!should_auto_watch(
            &Commands::Group {
                action: GroupAction::Query {
                    group: String::new(),
                    cypher: String::new(),
                    combined: false,
                },
            },
            root
        ));
    }

    /// The local backend's command is the graph's writer, so the auto-watch
    /// starts after it; the daemon backend's writes go through the watcher,
    /// so it starts first. A command the auto-watch does not apply to has no
    /// timing at all.
    #[test]
    fn auto_watch_timing_follows_the_backend() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let index = Commands::Index {
            full: false,
            no_embed: false,
        };
        std::env::set_var(infigraph_core::BACKEND_ENV, infigraph_core::LOCAL_BACKEND);
        assert_eq!(
            auto_watch_timing(&index, tmp.path()),
            Some(AutoWatch::After)
        );
        std::env::set_var(infigraph_core::BACKEND_ENV, "daemon");
        assert_eq!(
            auto_watch_timing(&index, tmp.path()),
            Some(AutoWatch::Before)
        );
        assert_eq!(
            auto_watch_timing(
                &Commands::Query {
                    cypher: String::new()
                },
                tmp.path()
            ),
            None
        );
        std::env::remove_var(infigraph_core::BACKEND_ENV);
    }

    /// With the persisted watch policy disabled, `should_auto_watch` must
    /// return false even for a command that would otherwise auto-watch --
    /// closes Task 12's stubbed `write_watch_policy_to_config` so
    /// `infigraph watch disable` actually suppresses future auto-starts.
    #[test]
    fn should_auto_watch_respects_watch_enabled_policy() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("INFIGRAPH_WATCH_ENABLED", "0");
        assert!(!should_auto_watch(
            &Commands::Index {
                full: false,
                no_embed: false,
            },
            tmp.path()
        ));
        std::env::remove_var("INFIGRAPH_WATCH_ENABLED");
    }

    /// Regression for the read/write root mismatch: `should_auto_watch` must
    /// consult the *given* root's persisted policy, not a cwd-based lookup --
    /// `infigraph --root /project watch disable` run from an unrelated cwd
    /// must still suppress auto-watch for `/project`.
    #[test]
    fn should_auto_watch_respects_policy_written_for_the_given_root() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("INFIGRAPH_WATCH_ENABLED");
        let tmp = tempfile::tempdir().unwrap();
        infigraph_core::watch::config::write_watch_policy(
            tmp.path(),
            infigraph_core::daemon_protocol::WatchRole::Code,
            false,
        )
        .unwrap();
        assert!(!should_auto_watch(
            &Commands::Index {
                full: false,
                no_embed: false,
            },
            tmp.path()
        ));
    }
}
