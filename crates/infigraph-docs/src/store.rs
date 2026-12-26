use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Buffer-pool budget for a doc store.
///
/// The default is 0, meaning auto-detect a fraction of system RAM. Doc
/// stores are opened per operation across the CLI, MCP tools and the doc
/// watcher rather than held, so several can be live at once, and lbug treats
/// `Database` instances as a bounded resource -- its own test config lowers
/// `max_db_size` noting that it "limits the number of databases which can be
/// open in a single process".
///
/// Unlike the graph's read-only budget this handle also serves bulk
/// indexing, so it is set larger and was measured rather than assumed: the
/// `combined_docs` + `doc_bm25_cache` suites, which do real doc indexing,
/// showed no regression. The largest `docs.kuzu` on hand is ~70MB, so a
/// realistic working set still fits entirely.
const DOC_POOL_BYTES: u64 = 512 * 1024 * 1024;

use anyhow::{Context, Result};
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use kuzu::{Connection, Database, SystemConfig};
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;

use crate::backend::DocBackend;
use crate::chunk::Chunk;
use crate::code_links::{CodeLinkRow, LinkKind};
use crate::extract::ExtractedDoc;
// The one Cypher escaper, shared with infigraph-core: this crate used to
// carry a quote-only copy, which silently dropped backslashes.
use infigraph_core::daemon_protocol::DocAck;
use infigraph_core::escape_str;
use infigraph_core::graph::rows::Rows;

/// Whether `table` exists in the catalog. `table` is a `Pipeline_<plugin_id>`
/// name built from a validated plugin id. The one probe both the schema check
/// and the delete use, so neither decides by reading an error message.
fn plugin_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let mut rows = conn
        .query(&format!(
            "CALL show_tables() WHERE name = '{table}' RETURN name"
        ))
        .map_err(|e| anyhow::anyhow!("list tables: {e}"))?;
    Ok(rows.next().is_some())
}

/// A plugin property as a backend stores it: text, or -- for a `STRING[]`
/// column -- the list's elements. Shared by every backend, so they agree on
/// what a declared type means.
pub(crate) enum PluginValue {
    Text(String),
    List(Vec<String>),
}

fn json_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The schema's columns that `properties` has a value for, shaped by the
/// declared type. Scalars go as text (the database casts `'42'` to an
/// `INT64`, `'true'` to a `BOOL`, `'2.5'` to a `DOUBLE`, and rejects a value
/// that does not fit). A list must not: its JSON text would be cast into
/// elements that keep their JSON quotes (`"x"` instead of `x`).
pub(crate) fn plugin_values(
    properties: &serde_json::Map<String, serde_json::Value>,
    schema: &[(String, String)],
) -> Vec<(String, PluginValue)> {
    schema
        .iter()
        .filter_map(|(col, col_type)| {
            let value = properties.get(col.as_str())?;
            let shaped = if col_type.eq_ignore_ascii_case("STRING[]") {
                PluginValue::List(match value {
                    serde_json::Value::Array(items) => items.iter().map(json_text).collect(),
                    other => vec![json_text(other)],
                })
            } else {
                PluginValue::Text(json_text(value))
            };
            Some((col.clone(), shaped))
        })
        .collect()
}

fn fwd_slash_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

const CREATE_SCHEMA: &[&str] = &[
    "CREATE NODE TABLE IF NOT EXISTS Document(
        id STRING,
        title STRING,
        file STRING,
        format STRING,
        content_hash STRING,
        page_count INT64,
        chunk_count INT64,
        PRIMARY KEY(id)
    )",
    "CREATE NODE TABLE IF NOT EXISTS Chunk(
        id STRING,
        doc_file STRING,
        idx INT64,
        heading STRING,
        text STRING,
        start_offset INT64,
        end_offset INT64,
        page INT64,
        content_hash STRING,
        PRIMARY KEY(id)
    )",
    "CREATE REL TABLE IF NOT EXISTS HAS_CHUNK(FROM Document TO Chunk)",
    "CREATE NODE TABLE IF NOT EXISTS Source(
        id STRING,
        source_type STRING,
        base_url STRING,
        space_key STRING,
        last_synced STRING,
        PRIMARY KEY(id)
    )",
    "CREATE REL TABLE IF NOT EXISTS FROM_SOURCE(FROM Document TO Source)",
    "CREATE REL TABLE IF NOT EXISTS LINKS_TO(FROM Document TO Document, url STRING, link_type STRING)",
    "CREATE NODE TABLE IF NOT EXISTS PipelineCore(id STRING, name STRING, doc_id STRING, plugin_id STRING, inputs STRING[], outputs STRING[], PRIMARY KEY(id))",
    "CREATE REL TABLE IF NOT EXISTS DEFINED_IN(FROM PipelineCore TO Document, ONE_MANY)",
    "CREATE REL TABLE IF NOT EXISTS DEPENDS_ON(FROM PipelineCore TO PipelineCore, dep_type STRING, MANY_MANY)",
];

pub struct DocStore {
    db: Database,
    /// Cross-process identity lock on `<db>.lock` (`docs.kuzu.lock`), held
    /// for the store's lifetime so a crashed holder is identifiable by its
    /// stale payload -- the signal `unclean_shutdown_wal_holder` needs to
    /// refuse a WAL replay that would crash the process (R3.1.3 / #93).
    /// Best-effort: `None` when another live process already holds it, in
    /// which case Kuzu's own file lock remains the arbiter exactly as
    /// before this field existed. Declared before the turn below, so it is
    /// released first: the next store of this file in this process then
    /// finds the lock free and records its own identity in it.
    _write_lock: Option<infigraph_core::lockfile::LockFile>,
    /// This file's one turn in the process. Last, so the database is closed
    /// and the identity lock released before another open goes ahead.
    _db_guard: OpenStore,
}

/// One open [`DocStore`] per store file in a process: a second `Database`
/// on a file this process already has open is refused by the engine, and was
/// never safe. Keyed by the file, so the stores of different projects, which
/// one process can serve side by side, do not wait for each other; one lock
/// for the whole process made a reindex in one project hold up every read
/// and the start of every other.
static OPEN_STORES: Mutex<Vec<StoreTurns>> = Mutex::new(Vec::new());

/// One store file's gate, and how many guards hold or wait for it. Counted
/// under [`OPEN_STORES`]' own lock, so the last one to go removes the entry
/// and no entry is removed under anyone.
struct StoreTurns {
    path: std::path::PathBuf,
    gate: Arc<StoreGate>,
    users: usize,
}

#[derive(Default)]
struct StoreGate {
    open: Mutex<bool>,
    closed: std::sync::Condvar,
}

/// The turn at one store file, held for the store's life.
struct OpenStore {
    path: std::path::PathBuf,
    gate: Arc<StoreGate>,
}

impl OpenStore {
    /// Wait for `path`'s store to be closed in this process, and take the
    /// turn. Guards nothing but exclusivity, so no lock here is poisoned by
    /// a panic while a store was open: treating that as an open failure used
    /// to cascade into a wiped docs store (#144).
    fn wait_for(path: &Path) -> Self {
        let path = infigraph_core::project::canonicalize_lenient(path);
        let gate = {
            let mut stores = OPEN_STORES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match stores.iter_mut().find(|turns| turns.path == path) {
                Some(turns) => {
                    turns.users += 1;
                    Arc::clone(&turns.gate)
                }
                None => {
                    let gate = Arc::new(StoreGate::default());
                    stores.push(StoreTurns {
                        path: path.clone(),
                        gate: Arc::clone(&gate),
                        users: 1,
                    });
                    gate
                }
            }
        };
        let mut open = gate
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *open {
            open = gate
                .closed
                .wait(open)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *open = true;
        drop(open);
        Self { path, gate }
    }
}

impl Drop for OpenStore {
    fn drop(&mut self) {
        *self
            .gate
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.gate.closed.notify_one();
        // Forget a file nobody holds or waits for.
        let mut stores = OPEN_STORES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = stores.iter().position(|turns| turns.path == self.path) {
            stores[at].users -= 1;
            if stores[at].users == 0 {
                stores.swap_remove(at);
            }
        }
    }
}

impl DocStore {
    pub fn open(path: &Path) -> Result<Self> {
        // The parent first: the turn is keyed by the file's real path,
        // which has one spelling only once its directory exists.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let guard = OpenStore::wait_for(path);
        // Preflight: a truncated/corrupt file can abort or segfault inside
        // `Database::new` before any `Result` exists. Reject it here so
        // `DocIndex::init`'s wipe-and-rebuild recovery runs instead.
        infigraph_core::graph::validate_db_file(path)?;

        // Second preflight, same crash class (R3.1.3 / #93, mirroring the
        // code graph's fix for #92): an unreplayed WAL left by a dead
        // holder can crash Kuzu's WAL-replay-on-open with SIGBUS before
        // any `Result` exists. Must run BEFORE the try_acquire below --
        // acquiring the lock overwrites the dead holder's payload, which
        // is exactly the evidence this check reads.
        let lock_path = infigraph_core::graph::db_lock_path(path);
        if let Some(pid) = infigraph_core::graph::unclean_shutdown_wal_holder(path, &lock_path) {
            anyhow::bail!(
                "docs store {} has an unreplayed WAL from process {pid}, which is no longer \
                 running (unclean shutdown) -- refusing to open it directly since WAL replay \
                 in this state can crash the whole process; docs are derived data, so the \
                 wipe-and-rebuild recovery in DocIndex::init handles this automatically",
                path.display()
            );
        }

        // Best-effort identity lock (see the field's doc comment). A live
        // holder means proceed without it -- today's behavior, no new
        // failure mode; Kuzu's own lock still arbitrates actual access.
        let write_lock = infigraph_core::lockfile::try_acquire(&lock_path, "docs-write")
            .ok()
            .flatten();

        let db = Database::new(
            path,
            infigraph_core::pools::lbug_config(
                SystemConfig::default().buffer_pool_size(DOC_POOL_BYTES),
            ),
        )
        .map_err(|e| anyhow::anyhow!("failed to open docs kuzu db: {e}"))?;
        let store = Self {
            db,
            _write_lock: write_lock,
            _db_guard: guard,
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Open `root`'s document store to read it, never creating one.
    ///
    /// `open` creates a store that does not exist, which for a read would
    /// opt the project back in. So this checks first, and checks again
    /// under the shared docs lock: `clean-docs` takes that lock exclusively
    /// to delete, so the store cannot vanish between the check and the open.
    /// The first check also keeps the lock from creating an `.infigraph/`
    /// that is gone.
    pub fn open_for_read(root: &Path) -> Result<DocStoreRead> {
        use infigraph_core::docs_switch::{docs_store_path, lock_docs_read, DocsNotIndexed};
        let path = docs_store_path(root);
        if !path.exists() {
            return Err(DocsNotIndexed.into());
        }
        let lock = lock_docs_read(root)?;
        if !path.exists() {
            return Err(DocsNotIndexed.into());
        }
        Ok(DocStoreRead {
            store: DocStore::open(&path)?,
            _lock: lock,
        })
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.connection()?;
        for ddl in CREATE_SCHEMA
            .iter()
            .chain(crate::code_link_store::CODE_LINK_DDL.iter())
            .chain(std::iter::once(&crate::ack_store::DOC_ACK_DDL))
        {
            conn.query(ddl)
                .map_err(|e| anyhow::anyhow!("schema DDL failed: {e}"))?;
        }
        Ok(())
    }

    pub fn connection(&self) -> Result<Connection<'_>> {
        Connection::new(&self.db).map_err(|e| anyhow::anyhow!("failed to create connection: {e}"))
    }

    pub fn get_doc_hashes(&self) -> Result<HashMap<String, String>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_doc_hashes()
    }

    pub fn upsert_all_parquet(&self, docs: &[&ExtractedDoc], chunks: &[&Chunk]) -> Result<()> {
        let conn = self.connection()?;

        // Delete existing data for changed files
        let file_list: Vec<String> = docs
            .iter()
            .map(|d| format!("'{}'", escape_str(&d.file)))
            .collect();
        if !file_list.is_empty() {
            let files_in = file_list.join(", ");
            let _ = conn.query(&format!(
                "MATCH (c:Chunk) WHERE c.doc_file IN [{}] DETACH DELETE c",
                files_in
            ));
            let _ = conn.query(&format!(
                "MATCH (d:Document) WHERE d.file IN [{}] DETACH DELETE d",
                files_in
            ));
            // A re-indexed document's links are replaced, not kept: the caller
            // records the new ones after this write.
            let changed: Vec<&str> = docs.iter().map(|d| d.file.as_str()).collect();
            crate::code_link_store::delete_rows(&conn, &changed)?;
        }

        let tmp_dir = tempfile::tempdir().context("create temp dir")?;

        // Write Document parquet
        {
            let ids: Vec<&str> = docs.iter().map(|d| d.file.as_str()).collect();
            let titles: Vec<Option<&str>> = docs.iter().map(|d| d.title.as_deref()).collect();
            let files: Vec<&str> = docs.iter().map(|d| d.file.as_str()).collect();
            let formats: Vec<&str> = docs.iter().map(|d| d.format.as_str()).collect();
            let hashes: Vec<&str> = docs.iter().map(|d| d.content_hash.as_str()).collect();
            let page_counts: Vec<i64> = docs
                .iter()
                .map(|d| d.page_count.unwrap_or(0) as i64)
                .collect();
            let chunk_counts: Vec<i64> = docs
                .iter()
                .map(|d| chunks.iter().filter(|c| c.doc_file == d.file).count() as i64)
                .collect();

            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("title", DataType::Utf8, true),
                Field::new("file", DataType::Utf8, false),
                Field::new("format", DataType::Utf8, false),
                Field::new("content_hash", DataType::Utf8, false),
                Field::new("page_count", DataType::Int64, false),
                Field::new("chunk_count", DataType::Int64, false),
            ]));

            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(ids)),
                    Arc::new(StringArray::from(titles)),
                    Arc::new(StringArray::from(files)),
                    Arc::new(StringArray::from(formats)),
                    Arc::new(StringArray::from(hashes)),
                    Arc::new(Int64Array::from(page_counts)),
                    Arc::new(Int64Array::from(chunk_counts)),
                ],
            )?;

            let path = tmp_dir.path().join("documents.parquet");
            let file = std::fs::File::create(&path)?;
            let props = WriterProperties::builder().build();
            let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
            writer.write(&batch)?;
            writer.close()?;

            conn.query(&format!("COPY Document FROM '{}'", fwd_slash_path(&path)))
                .map_err(|e| anyhow::anyhow!("COPY Document: {e}"))?;
        }

        // Write Chunk parquet
        if !chunks.is_empty() {
            let ids: Vec<&str> = chunks.iter().map(|c| c.id.as_str()).collect();
            let doc_files: Vec<&str> = chunks.iter().map(|c| c.doc_file.as_str()).collect();
            let indices: Vec<i64> = chunks.iter().map(|c| c.index as i64).collect();
            let headings: Vec<Option<&str>> = chunks.iter().map(|c| c.heading.as_deref()).collect();
            let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
            let start_offsets: Vec<i64> = chunks.iter().map(|c| c.start_offset as i64).collect();
            let end_offsets: Vec<i64> = chunks.iter().map(|c| c.end_offset as i64).collect();
            let pages: Vec<i64> = chunks.iter().map(|c| c.page.unwrap_or(0) as i64).collect();
            let hashes: Vec<&str> = chunks.iter().map(|c| c.content_hash.as_str()).collect();

            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("doc_file", DataType::Utf8, false),
                Field::new("idx", DataType::Int64, false),
                Field::new("heading", DataType::Utf8, true),
                Field::new("text", DataType::Utf8, false),
                Field::new("start_offset", DataType::Int64, false),
                Field::new("end_offset", DataType::Int64, false),
                Field::new("page", DataType::Int64, false),
                Field::new("content_hash", DataType::Utf8, false),
            ]));

            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(ids)),
                    Arc::new(StringArray::from(doc_files)),
                    Arc::new(Int64Array::from(indices)),
                    Arc::new(StringArray::from(headings)),
                    Arc::new(StringArray::from(texts)),
                    Arc::new(Int64Array::from(start_offsets)),
                    Arc::new(Int64Array::from(end_offsets)),
                    Arc::new(Int64Array::from(pages)),
                    Arc::new(StringArray::from(hashes)),
                ],
            )?;

            let path = tmp_dir.path().join("chunks.parquet");
            let file = std::fs::File::create(&path)?;
            let props = WriterProperties::builder().build();
            let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
            writer.write(&batch)?;
            writer.close()?;

            conn.query(&format!("COPY Chunk FROM '{}'", fwd_slash_path(&path)))
                .map_err(|e| anyhow::anyhow!("COPY Chunk: {e}"))?;
        }

        // Write HAS_CHUNK edges
        if !chunks.is_empty() {
            let froms: Vec<&str> = chunks.iter().map(|c| c.doc_file.as_str()).collect();
            let tos: Vec<&str> = chunks.iter().map(|c| c.id.as_str()).collect();

            let schema = Arc::new(Schema::new(vec![
                Field::new("from", DataType::Utf8, false),
                Field::new("to", DataType::Utf8, false),
            ]));

            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(froms)),
                    Arc::new(StringArray::from(tos)),
                ],
            )?;

            let path = tmp_dir.path().join("has_chunk.parquet");
            let file = std::fs::File::create(&path)?;
            let props = WriterProperties::builder().build();
            let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
            writer.write(&batch)?;
            writer.close()?;

            conn.query(&format!("COPY HAS_CHUNK FROM '{}'", fwd_slash_path(&path)))
                .map_err(|e| anyhow::anyhow!("COPY HAS_CHUNK: {e}"))?;
        }

        Ok(())
    }

    pub fn upsert_source(
        &self,
        id: &str,
        source_type: &str,
        base_url: &str,
        space_key: &str,
    ) -> Result<()> {
        let conn = self.connection()?;
        let _ = conn.query(&format!(
            "MATCH (s:Source) WHERE s.id = '{}' DETACH DELETE s",
            escape_str(id)
        ));
        conn.query(&format!(
            "CREATE (s:Source {{id: '{}', source_type: '{}', base_url: '{}', space_key: '{}', last_synced: '{}'}})",
            escape_str(id),
            escape_str(source_type),
            escape_str(base_url),
            escape_str(space_key),
            chrono::Utc::now().to_rfc3339(),
        ))
        .map_err(|e| anyhow::anyhow!("create Source: {e}"))?;
        Ok(())
    }

    pub fn link_doc_to_source(&self, doc_id: &str, source_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.query(&format!(
            "MATCH (d:Document), (s:Source) WHERE d.id = '{}' AND s.id = '{}' CREATE (d)-[:FROM_SOURCE]->(s)",
            escape_str(doc_id),
            escape_str(source_id),
        ))
        .map_err(|e| anyhow::anyhow!("link FROM_SOURCE: {e}"))?;
        Ok(())
    }

    pub fn get_docs_by_source(&self, source_id: &str) -> Result<Vec<String>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_docs_by_source(source_id)
    }

    pub fn delete_docs_by_ids(&self, doc_ids: &[&str]) -> Result<()> {
        if doc_ids.is_empty() {
            return Ok(());
        }
        self.delete_pipelines_for_docs(doc_ids)?;
        let conn = self.connection()?;
        let id_list: String = doc_ids
            .iter()
            .map(|id| format!("'{}'", escape_str(id)))
            .collect::<Vec<_>>()
            .join(", ");
        conn.query(&format!(
            "MATCH (c:Chunk) WHERE c.doc_file IN [{}] DETACH DELETE c",
            id_list
        ))
        .map_err(|e| anyhow::anyhow!("delete stale chunks: {e}"))?;
        crate::code_link_store::delete_rows(&conn, doc_ids)?;
        conn.query(&format!(
            "MATCH (d:Document) WHERE d.id IN [{}] DETACH DELETE d",
            id_list
        ))
        .map_err(|e| anyhow::anyhow!("delete stale documents: {e}"))?;
        Ok(())
    }

    /// Deletes the pipeline rows of the given documents: each document's
    /// `PipelineCore` nodes and their `Pipeline_<plugin_id>` detail rows.
    /// `delete_docs_by_ids` calls it, so every way a document goes away
    /// (stale prune, a deleted Confluence page) takes its pipelines with it.
    pub fn delete_pipelines_for_docs(&self, doc_ids: &[&str]) -> Result<()> {
        if doc_ids.is_empty() {
            return Ok(());
        }
        let _phase =
            infigraph_core::write_phase::enter(&"docs: delete pipeline rows", doc_ids.len() as u64);
        let conn = self.connection()?;
        let id_list = doc_ids
            .iter()
            .map(|id| format!("'{}'", escape_str(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let cores: Vec<(String, String)> = conn
            .query(&format!(
                "MATCH (p:PipelineCore) WHERE p.doc_id IN [{id_list}] RETURN p.id, p.plugin_id"
            ))
            .map(Rows::from)
            .map_err(|e| anyhow::anyhow!("find pipelines of deleted documents: {e}"))?
            .map(|r| (r[0].to_string(), r[1].to_string()))
            .collect();
        if cores.is_empty() {
            return Ok(());
        }
        let mut by_plugin: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
        for (id, plugin) in &cores {
            by_plugin.entry(plugin).or_default().push(id);
        }
        for (plugin, ids) in by_plugin {
            if !infigraph_pipeline_plugin::is_valid_plugin_id(plugin) {
                continue;
            }
            // A plugin whose table was never created has nothing to delete.
            if !plugin_table_exists(&conn, &format!("Pipeline_{plugin}"))? {
                continue;
            }
            let ids = ids
                .iter()
                .map(|id| format!("'{}'", escape_str(id)))
                .collect::<Vec<_>>()
                .join(", ");
            conn.query(&format!(
                "MATCH (x:Pipeline_{plugin}) WHERE x.id IN [{ids}] DELETE x"
            ))
            .map_err(|e| anyhow::anyhow!("delete Pipeline_{plugin} rows: {e}"))?;
        }
        conn.query(&format!(
            "MATCH (p:PipelineCore) WHERE p.doc_id IN [{id_list}] DETACH DELETE p"
        ))
        .map_err(|e| anyhow::anyhow!("delete pipelines of deleted documents: {e}"))?;
        Ok(())
    }

    pub fn ensure_document_node(&self, doc_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.query(&format!(
            "MERGE (d:Document {{id: '{}'}})",
            escape_str(doc_id),
        ))
        .map_err(|e| anyhow::anyhow!("ensure document node: {e}"))?;
        Ok(())
    }

    pub fn create_link(
        &self,
        from_doc_id: &str,
        to_doc_id: &str,
        url: &str,
        link_type: &str,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.query(&format!(
            "MATCH (a:Document), (b:Document) WHERE a.id = '{}' AND b.id = '{}' \
             CREATE (a)-[:LINKS_TO {{url: '{}', link_type: '{}'}}]->(b)",
            escape_str(from_doc_id),
            escape_str(to_doc_id),
            escape_str(url),
            escape_str(link_type),
        ))
        .map_err(|e| anyhow::anyhow!("create LINKS_TO: {e}"))?;
        Ok(())
    }

    pub fn delete_links_from(&self, doc_id: &str) -> Result<()> {
        let conn = self.connection()?;
        let _ = conn.query(&format!(
            "MATCH (a:Document)-[r:LINKS_TO]->() WHERE a.id = '{}' DELETE r",
            escape_str(doc_id),
        ));
        Ok(())
    }

    pub fn stats(&self) -> Result<DocStoreStats> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).stats()
    }

    /// Creates `Pipeline_<plugin_id>` for the plugin's columns. `CREATE ... IF NOT
    /// EXISTS` does not alter a table, so an existing one whose columns are not
    /// the plugin's now is reported rather than written against in its old shape.
    pub fn ensure_plugin_table(&self, plugin_id: &str, columns: &[(String, String)]) -> Result<()> {
        if !infigraph_pipeline_plugin::is_valid_plugin_id(plugin_id) {
            anyhow::bail!("'{plugin_id}' is not a valid pipeline plugin id");
        }
        let conn = self.connection()?;
        let table = format!("Pipeline_{plugin_id}");
        if plugin_table_exists(&conn, &table)? {
            let rows = conn
                .query(&format!("CALL table_info('{table}') RETURN *"))
                .map(Rows::from)
                .map_err(|e| anyhow::anyhow!("inspect {table}: {e}"))?;
            let mut existing: Vec<(String, String)> = rows
                .map(|r| (r[1].to_string(), r[2].to_string().to_ascii_uppercase()))
                .filter(|(name, _)| name != "id")
                .collect();
            let mut wanted: Vec<(String, String)> = columns
                .iter()
                .map(|(n, t)| (n.clone(), t.to_ascii_uppercase()))
                .collect();
            existing.sort();
            wanted.sort();
            if existing != wanted {
                anyhow::bail!(
                    "pipeline plugin '{plugin_id}' changed its schema since its table was \
                     created (table has {existing:?}, plugin declares {wanted:?}); run \
                     `infigraph reindex-docs` to rebuild the document store"
                );
            }
            return Ok(());
        }
        let mut col_defs = String::from("id STRING");
        for (name, col_type) in columns {
            col_defs.push_str(&format!(", {} {}", name, col_type));
        }
        let ddl = format!("CREATE NODE TABLE IF NOT EXISTS {table}({col_defs}, PRIMARY KEY(id))");
        conn.query(&ddl)
            .map_err(|e| anyhow::anyhow!("ensure_plugin_table DDL: {e}"))?;
        Ok(())
    }

    /// Upsert a pipeline core record.
    pub fn upsert_pipeline_core(&self, record: &PipelineCoreRecord) -> Result<()> {
        let conn = self.connection()?;
        // Delete existing if present
        let _ = conn.query(&format!(
            "MATCH (p:PipelineCore) WHERE p.id = '{}' DETACH DELETE p",
            escape_str(&record.id)
        ));
        // Build list literals
        let inputs_str = record
            .inputs
            .iter()
            .map(|s| format!("'{}'", escape_str(s)))
            .collect::<Vec<_>>()
            .join(",");
        let outputs_str = record
            .outputs
            .iter()
            .map(|s| format!("'{}'", escape_str(s)))
            .collect::<Vec<_>>()
            .join(",");
        conn.query(&format!(
            "CREATE (p:PipelineCore {{id: '{}', name: '{}', doc_id: '{}', plugin_id: '{}', inputs: [{}], outputs: [{}]}})",
            escape_str(&record.id),
            escape_str(&record.name),
            escape_str(&record.doc_id),
            escape_str(&record.plugin_id),
            inputs_str,
            outputs_str,
        ))
        .map_err(|e| anyhow::anyhow!("create PipelineCore: {e}"))?;
        Ok(())
    }

    /// Upsert plugin-specific properties into Pipeline_<plugin_id> table.
    pub fn upsert_plugin_properties(
        &self,
        pipeline_id: &str,
        plugin_id: &str,
        properties: &serde_json::Map<String, serde_json::Value>,
        schema: &[(String, String)],
    ) -> Result<()> {
        let conn = self.connection()?;
        let table = format!("Pipeline_{}", plugin_id);
        let esc_id = escape_str(pipeline_id);
        // Delete existing
        let _ = conn.query(&format!(
            "MATCH (p:{}) WHERE p.id = '{}' DELETE p",
            table, esc_id
        ));
        // Build property assignments
        let mut props = format!("id: '{}'", esc_id);
        for (col_name, value) in plugin_values(properties, schema) {
            let literal = match value {
                PluginValue::Text(s) => format!("'{}'", escape_str(&s)),
                PluginValue::List(items) => {
                    let items: Vec<String> = items
                        .iter()
                        .map(|i| format!("'{}'", escape_str(i)))
                        .collect();
                    format!("[{}]", items.join(","))
                }
            };
            props.push_str(&format!(", {col_name}: {literal}"));
        }
        conn.query(&format!("CREATE (p:{} {{{}}})", table, props))
            .map_err(|e| anyhow::anyhow!("upsert plugin properties: {e}"))?;
        Ok(())
    }

    /// Link a pipeline core to a document via DEFINED_IN edge.
    pub fn link_pipeline_core_to_doc(&self, pipeline_id: &str, doc_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.query(&format!(
            "MATCH (p:PipelineCore), (d:Document) WHERE p.id = '{}' AND d.id = '{}' MERGE (p)-[:DEFINED_IN]->(d)",
            escape_str(pipeline_id),
            escape_str(doc_id),
        ))
        .map_err(|e| anyhow::anyhow!("link DEFINED_IN: {e}"))?;
        Ok(())
    }

    /// Link pipeline dependencies using PipelineCore inputs/outputs matching.
    /// Cross-plugin: if plugin A's output matches plugin B's input, creates DEPENDS_ON edge.
    pub fn link_pipeline_dependencies(&self) -> Result<usize> {
        let cores = self.get_all_pipeline_cores(None)?;
        if cores.len() < 2 {
            return Ok(0);
        }

        let conn = self.connection()?;
        // Clear old edges
        let _ = conn.query("MATCH ()-[r:DEPENDS_ON]->() DELETE r");

        let mut count = 0;
        for producer in &cores {
            if producer.outputs.is_empty() {
                continue;
            }
            for consumer in &cores {
                if consumer.id == producer.id || consumer.inputs.is_empty() {
                    continue;
                }
                // Check if any output of producer matches any input of consumer
                let has_match = producer
                    .outputs
                    .iter()
                    .any(|out| consumer.inputs.iter().any(|inp| inp == out));
                if has_match {
                    conn.query(&format!(
                        "MATCH (a:PipelineCore), (b:PipelineCore) WHERE a.id = '{}' AND b.id = '{}' CREATE (a)-[:DEPENDS_ON {{dep_type: 'data'}}]->(b)",
                        escape_str(&consumer.id),
                        escape_str(&producer.id),
                    ))
                    .map_err(|e| anyhow::anyhow!("create DEPENDS_ON: {e}"))?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    /// Get all PipelineCore records, optionally filtered by plugin_id.
    pub fn get_all_pipeline_cores(
        &self,
        plugin_id: Option<&str>,
    ) -> Result<Vec<PipelineCoreRecord>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_all_pipeline_cores(plugin_id)
    }

    pub fn get_pipeline_core(&self, pipeline_id: &str) -> Result<Option<PipelineCoreRecord>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_pipeline_core(pipeline_id)
    }

    pub fn impact_analysis(&self, table_name: &str, max_depth: u32) -> Result<Vec<ImpactResult>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).impact_analysis(table_name, max_depth)
    }

    pub fn get_pipeline_deps(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_pipeline_deps()
    }

    pub fn query_plugin_table(
        &self,
        plugin_id: &str,
        field: &str,
        value: &str,
    ) -> Result<Vec<serde_json::Value>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).query_plugin_table(plugin_id, field, value)
    }

    pub fn pipeline_core_count(&self) -> Result<usize> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).pipeline_core_count()
    }

    pub fn get_all_chunks(&self) -> Result<Vec<(String, String)>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_all_chunks()
    }

    pub fn get_chunk_ids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_chunk_ids()
    }

    pub fn get_chunk_details(&self, chunk_ids: &[&str]) -> Result<Vec<ChunkDetail>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).get_chunk_details(chunk_ids)
    }
}

/// A `DocStore` opened for reading, holding the shared docs lock. Fields
/// drop in order, so the store closes before the lock is released.
pub struct DocStoreRead {
    store: DocStore,
    _lock: infigraph_core::lockfile::LockFile,
}

impl std::ops::Deref for DocStoreRead {
    type Target = DocStore;
    fn deref(&self) -> &DocStore {
        &self.store
    }
}

#[derive(Debug)]
pub struct DocStoreStats {
    pub document_count: usize,
    pub chunk_count: usize,
}

#[derive(Debug, Clone)]
pub struct ChunkDetail {
    pub id: String,
    pub doc_file: String,
    pub index: usize,
    pub heading: Option<String>,
    pub text: String,
    pub start_offset: usize,
    pub end_offset: usize,
    pub page: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct PipelineCoreRecord {
    pub id: String,
    pub name: String,
    pub doc_id: String,
    pub plugin_id: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ImpactResult {
    pub pipeline_id: String,
    pub pipeline_name: String,
    pub impact_type: String,
    pub depth: u32,
    pub path: String,
}

impl DocBackend for DocStore {
    fn get_doc_hashes(&self) -> Result<HashMap<String, String>> {
        self.get_doc_hashes()
    }

    fn upsert_docs(&self, docs: &[&ExtractedDoc], chunks: &[&Chunk]) -> Result<()> {
        self.upsert_all_parquet(docs, chunks)
    }

    fn delete_docs_by_ids(&self, doc_ids: &[&str]) -> Result<()> {
        self.delete_docs_by_ids(doc_ids)
    }

    fn replace_code_links(&self, doc_file: &str, rows: &[CodeLinkRow]) -> Result<()> {
        self.replace_code_links(doc_file, rows)
    }

    fn code_links_for(&self, kind: LinkKind, targets: &[String]) -> Result<Vec<CodeLinkRow>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).code_links_for(kind, targets)
    }

    fn code_link_rows(&self, kind: LinkKind) -> Result<Vec<CodeLinkRow>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).code_link_rows(kind)
    }

    fn code_link_scans(&self) -> Result<HashMap<String, i64>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).code_link_scans()
    }

    fn doc_acks(&self, targets: &[String]) -> Result<HashMap<String, DocAck>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).doc_acks(targets)
    }

    fn all_doc_acks(&self) -> Result<Vec<DocAck>> {
        let conn = self.connection()?;
        crate::query::DocQuery::new(&conn).all_doc_acks()
    }

    fn upsert_acks(&self, acks: &[DocAck], drop: &[String]) -> Result<(usize, usize)> {
        self.upsert_acks(acks, drop)
    }

    fn delete_pipelines_for_docs(&self, doc_ids: &[&str]) -> Result<()> {
        self.delete_pipelines_for_docs(doc_ids)
    }

    fn ensure_document_node(&self, doc_id: &str) -> Result<()> {
        self.ensure_document_node(doc_id)
    }

    fn upsert_source(
        &self,
        id: &str,
        source_type: &str,
        base_url: &str,
        space_key: &str,
    ) -> Result<()> {
        self.upsert_source(id, source_type, base_url, space_key)
    }

    fn link_doc_to_source(&self, doc_id: &str, source_id: &str) -> Result<()> {
        self.link_doc_to_source(doc_id, source_id)
    }

    fn get_docs_by_source(&self, source_id: &str) -> Result<Vec<String>> {
        self.get_docs_by_source(source_id)
    }

    fn create_link(
        &self,
        from_doc_id: &str,
        to_doc_id: &str,
        url: &str,
        link_type: &str,
    ) -> Result<()> {
        self.create_link(from_doc_id, to_doc_id, url, link_type)
    }

    fn delete_links_from(&self, doc_id: &str) -> Result<()> {
        self.delete_links_from(doc_id)
    }

    fn get_all_chunks(&self) -> Result<Vec<(String, String)>> {
        self.get_all_chunks()
    }

    fn get_chunk_ids(&self) -> Result<std::collections::HashSet<String>> {
        self.get_chunk_ids()
    }

    fn get_chunk_details(&self, chunk_ids: &[&str]) -> Result<Vec<ChunkDetail>> {
        self.get_chunk_details(chunk_ids)
    }

    fn stats(&self) -> Result<DocStoreStats> {
        self.stats()
    }

    fn ensure_plugin_table(&self, plugin_id: &str, columns: &[(String, String)]) -> Result<()> {
        self.ensure_plugin_table(plugin_id, columns)
    }

    fn upsert_pipeline_core(&self, record: &PipelineCoreRecord) -> Result<()> {
        self.upsert_pipeline_core(record)
    }

    fn upsert_plugin_properties(
        &self,
        pipeline_id: &str,
        plugin_id: &str,
        properties: &serde_json::Map<String, serde_json::Value>,
        schema: &[(String, String)],
    ) -> Result<()> {
        self.upsert_plugin_properties(pipeline_id, plugin_id, properties, schema)
    }

    fn link_pipeline_core_to_doc(&self, pipeline_id: &str, doc_id: &str) -> Result<()> {
        self.link_pipeline_core_to_doc(pipeline_id, doc_id)
    }

    fn link_pipeline_dependencies(&self) -> Result<usize> {
        self.link_pipeline_dependencies()
    }

    fn get_all_pipeline_cores(&self, plugin_id: Option<&str>) -> Result<Vec<PipelineCoreRecord>> {
        self.get_all_pipeline_cores(plugin_id)
    }

    fn get_pipeline_core(&self, pipeline_id: &str) -> Result<Option<PipelineCoreRecord>> {
        self.get_pipeline_core(pipeline_id)
    }

    fn impact_analysis(&self, table_name: &str, max_depth: u32) -> Result<Vec<ImpactResult>> {
        self.impact_analysis(table_name, max_depth)
    }

    fn get_pipeline_deps(&self) -> Result<Vec<(String, String, String)>> {
        self.get_pipeline_deps()
    }

    fn query_plugin_table(
        &self,
        plugin_id: &str,
        field: &str,
        value: &str,
    ) -> Result<Vec<serde_json::Value>> {
        self.query_plugin_table(plugin_id, field, value)
    }

    fn pipeline_core_count(&self) -> Result<usize> {
        self.pipeline_core_count()
    }
}

/// Parse a Kuzu STRING[] column rendered via `.to_string()`.
/// Kuzu returns STRING[] as "[val1,val2,val3]".
pub(crate) fn parse_string_list(s: &str) -> Vec<String> {
    let trimmed = s.trim_matches(|c| c == '[' || c == ']');
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(',')
        .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One process can serve several worktrees, each with a document store
    /// of its own: a store that is open, for as long as a reindex takes,
    /// must not keep another worktree's store from opening.
    #[test]
    fn two_stores_at_different_paths_are_open_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let first = DocStore::open(&dir.path().join("a").join("docs.kuzu")).unwrap();

        let other = dir.path().join("b").join("docs.kuzu");
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let opener = std::thread::spawn(move || {
            let second = DocStore::open(&other).map(|_| ());
            let _ = opened_tx.send(second.map_err(|e| format!("{e:#}")));
        });
        let second = opened.recv_timeout(std::time::Duration::from_secs(20));
        drop(first);
        opener.join().unwrap();
        assert_eq!(
            second,
            Ok(Ok(())),
            "the second store waited for the first to close"
        );
    }

    /// The one thing the lock was for: a file has one open store in a
    /// process, however its path is spelled.
    #[test]
    fn a_second_open_of_one_store_waits_for_the_first_to_close() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        let path = dir.path().join("a").join("docs.kuzu");
        let first = DocStore::open(&path).unwrap();

        let spelled_otherwise = dir.path().join("a").join("..").join("a").join("docs.kuzu");
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let opener = std::thread::spawn(move || {
            let second = DocStore::open(&spelled_otherwise).map(|_| ());
            let _ = opened_tx.send(second.map_err(|e| format!("{e:#}")));
        });
        assert!(
            opened
                .recv_timeout(std::time::Duration::from_millis(700))
                .is_err(),
            "a second store was opened on a file that was already open"
        );
        drop(first);
        assert_eq!(
            opened.recv_timeout(std::time::Duration::from_secs(20)),
            Ok(Ok(())),
            "the second open never went ahead once the first store closed"
        );
        opener.join().unwrap();
    }

    /// A file stays listed while anyone holds or waits for it: forgotten
    /// under a waiter, the next open would make a turn of its own and put a
    /// second store on the file.
    #[test]
    fn a_third_open_waits_while_the_second_holds_the_store() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.kuzu");
        let first = DocStore::open(&path).unwrap();

        let (second_open_tx, second_open) = mpsc::channel();
        let (let_go_tx, let_go) = mpsc::channel::<()>();
        let second = {
            let path = path.clone();
            std::thread::spawn(move || {
                let store = DocStore::open(&path).unwrap();
                second_open_tx.send(()).unwrap();
                let _ = let_go.recv();
                drop(store);
            })
        };
        // The second is waiting when the first closes.
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        second_open
            .recv_timeout(Duration::from_secs(20))
            .expect("the second open never got its turn");

        let (third_open_tx, third_open) = mpsc::channel();
        let third = {
            let path = path.clone();
            std::thread::spawn(move || {
                let opened = DocStore::open(&path).map(|_| ());
                let _ = third_open_tx.send(opened.map_err(|e| format!("{e:#}")));
            })
        };
        assert!(
            third_open.recv_timeout(Duration::from_millis(700)).is_err(),
            "a third open went ahead while the second held the store"
        );
        let_go_tx.send(()).unwrap();
        assert_eq!(
            third_open.recv_timeout(Duration::from_secs(20)),
            Ok(Ok(())),
            "the third open never went ahead once the second closed"
        );
        second.join().unwrap();
        third.join().unwrap();
    }

    /// An open that fails gives its turn back, and a file nobody holds or
    /// waits for is forgotten.
    #[test]
    fn a_failed_open_gives_its_turn_back_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.kuzu");
        std::fs::write(&path, b"garbage, way below one page").unwrap();
        assert!(DocStore::open(&path).is_err());
        // A second try is refused the same way, not left waiting for a turn
        // the first never gave back.
        let again = path.clone();
        let (tried_tx, tried) = std::sync::mpsc::channel();
        let opener = std::thread::spawn(move || {
            let _ = tried_tx.send(DocStore::open(&again).is_err());
        });
        assert_eq!(
            tried.recv_timeout(std::time::Duration::from_secs(20)),
            Ok(true)
        );
        opener.join().unwrap();

        let real = infigraph_core::project::canonicalize_lenient(&path);
        let stores = OPEN_STORES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            !stores.iter().any(|turns| turns.path == real),
            "a file nobody holds is still listed"
        );
    }

    #[test]
    fn open_truncated_docs_db_file_returns_err() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("docs.kuzu");
        std::fs::write(&db_path, b"garbage, way below one page").unwrap();

        let err = DocStore::open(&db_path)
            .map(|_| ())
            .expect_err("truncated docs file must be rejected");
        assert!(
            err.to_string().contains("truncated/corrupt"),
            "unexpected error: {err}"
        );
    }
}
