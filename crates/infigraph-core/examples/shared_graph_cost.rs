//! What does it cost to keep every linked worktree of a repository in one graph?
//!
//! A measurement, not a feature: it builds synthetic graphs straight in the graph engine
//! (no indexing, no daemon) and times the same questions against three shapes.
//!
//! * `one` is today's shape for one checkout: `Symbol(id, name, file)` and `CALLS`.
//! * `shared` holds every checkout ("view") in one graph. A file version is stored once.
//!   Every symbol and every call carries `views`, a bit per view that holds it, and a
//!   query keeps a row when `views & mask <> 0`.
//! * `joined` is the same graph scoped by a join instead of a column:
//!   `(View)-[:HOLDS]->(FileVer)-[:DEFINES]->(Symbol)`.
//!
//! It answers three things the one-graph-per-repository design depends on: what a scoped
//! read costs next to an unscoped one, what an edit and a new view cost to write, and how
//! large the shared graph is next to one graph per checkout.
//!
//! ```text
//! cargo run --release -p infigraph-core --no-default-features --example shared_graph_cost
//! cargo run --release -p infigraph-core --no-default-features --example shared_graph_cost -- \
//!     --files 4000 --symbols-per-file 50 --calls-per-symbol 4 --views 6 \
//!     --changed-files 30 --big-view-changed 900 --samples 200
//! ```
//!
//! Two more measurements run when asked for, on a store of their own:
//!
//! * `--churn N`: N one-file edits spread over the views, then the size on disk after a
//!   checkpoint. Does the file grow without bound as bits are cleared and rows replaced?
//! * `--contend`: one view writes `--big-view-changed` files in chunks of 100 while
//!   another has a one-file edit waiting. With one writer that yields between chunks, the
//!   edit waits for one chunk and then for itself.
//!
//! Both write as the design's "Writes" says: a view's bit comes off the old version's rows
//! and edges, rows left with no view are deleted, and the new version goes in with the
//! bit. A one-file edit is one transaction; a chunk loads its new rows from files, as the
//! indexer writes a batch today. They time the store's own work. A real drain also parses
//! the files and resolves their calls.
//!
//! Spec: docs/superpowers/specs/2026-12-22-one-graph-per-repo-design.md

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kuzu::{Connection, Database, SystemConfig, Value};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Shape {
    files: usize,
    per_file: usize,
    calls: usize,
    views: usize,
    changed: usize,
    big_changed: usize,
    samples: usize,
    /// One-file edits to spread over the views before the store is sized again; 0 skips it.
    churn: usize,
    /// Whether to time a one-file edit behind another view's chunks.
    contend: bool,
}

impl Shape {
    fn from_args() -> Res<Self> {
        let mut shape = Shape {
            files: 4000,
            per_file: 50,
            calls: 4,
            views: 6,
            changed: 30,
            big_changed: 900,
            samples: 200,
            churn: 0,
            contend: false,
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            if flag == "--contend" {
                shape.contend = true;
                continue;
            }
            let value: usize = args
                .next()
                .ok_or_else(|| format!("{flag} needs a number"))?
                .parse()?;
            match flag.as_str() {
                "--files" => shape.files = value,
                "--symbols-per-file" => shape.per_file = value,
                "--calls-per-symbol" => shape.calls = value,
                "--views" => shape.views = value,
                "--changed-files" => shape.changed = value,
                "--big-view-changed" => shape.big_changed = value,
                "--samples" => shape.samples = value,
                "--churn" => shape.churn = value,
                other => return Err(format!("unknown flag {other}").into()),
            }
        }
        if !(2..=62).contains(&shape.views) {
            return Err("--views must be between 2 and 62".into());
        }
        Ok(shape)
    }

    fn symbols(&self) -> usize {
        self.files * self.per_file
    }

    fn path(&self, file: usize) -> String {
        format!("src/d{:03}/f{file:05}.rs", file / 40)
    }

    /// Two symbols in different files share each name, so a lookup by name is not a
    /// lookup by id.
    fn name(&self, symbol: usize) -> String {
        format!("n{}", symbol % (self.symbols() / 2).max(1))
    }

    /// The `j`th call out of `symbol`: mostly into the same directory, sometimes anywhere.
    fn callee(&self, symbol: usize, j: usize) -> usize {
        let h = mix(symbol as u64 * 31 + j as u64);
        let file = symbol / self.per_file;
        let target_file = if h % 10 < 7 {
            let dir = file - file % 40;
            (dir + (h >> 8) as usize % 40).min(self.files - 1)
        } else {
            (h >> 8) as usize % self.files
        };
        target_file * self.per_file + (h >> 32) as usize % self.per_file
    }
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Which version of each file each view holds: 0 is the version most views share, `k` is
/// view `k`'s own edit. View 0 edits nothing; the last view edits `big_changed` files.
struct Views {
    version: Vec<Vec<u8>>,
}

impl Views {
    fn new(shape: &Shape) -> Self {
        let mut version = vec![vec![0u8; shape.files]; shape.views];
        for (view, row) in version.iter_mut().enumerate().skip(1) {
            let want = if view == shape.views - 1 {
                shape.big_changed
            } else {
                shape.changed
            }
            .min(shape.files);
            let mut n = 0u64;
            let mut done = 0;
            while done < want {
                let file = mix(view as u64 * 1_000_003 + n) as usize % shape.files;
                n += 1;
                if row[file] == 0 {
                    row[file] = view as u8;
                    done += 1;
                }
            }
        }
        Views { version }
    }

    fn of(&self, view: usize, file: usize) -> u8 {
        self.version[view][file]
    }

    /// The views that hold `version` of `file`, as bits.
    fn mask(&self, file: usize, version: u8) -> i64 {
        (0..self.version.len())
            .filter(|&view| self.of(view, file) == version)
            .fold(0, |mask, view| mask | 1 << view)
    }

    fn versions_of(&self, file: usize) -> Vec<u8> {
        let mut all: Vec<u8> = (0..self.version.len())
            .map(|view| self.of(view, file))
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }
}

fn plain_id(shape: &Shape, symbol: usize) -> String {
    format!(
        "{}::{}",
        shape.path(symbol / shape.per_file),
        shape.name(symbol)
    )
}

fn versioned_id(shape: &Shape, symbol: usize, version: u8) -> String {
    format!("{}@{version}", plain_id(shape, symbol))
}

fn file_version_id(shape: &Shape, file: usize, version: u8) -> String {
    format!("{}@{version}", shape.path(file))
}

struct Store {
    _db: &'static Database,
    conn: Connection<'static>,
    path: PathBuf,
}

impl Store {
    fn open(path: PathBuf) -> Res<Self> {
        // Leaked on purpose: the connection borrows the database for the life of the process.
        let db: &'static Database =
            Box::leak(Box::new(Database::new(&path, SystemConfig::default())?));
        let conn = Connection::new(db)?;
        Ok(Store {
            _db: db,
            conn,
            path,
        })
    }

    fn run(&self, cypher: &str) -> Res<u64> {
        let mut rows = 0;
        for row in self.conn.query(cypher)? {
            row?;
            rows += 1;
        }
        Ok(rows)
    }

    fn bytes(&self) -> Res<u64> {
        self.run("CHECKPOINT")?;
        size_of(&self.path)
    }
}

fn size_of(path: &Path) -> Res<u64> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        total += size_of(&entry?.path())?;
    }
    Ok(total)
}

fn write_csv(dir: &Path, name: &str, body: &str) -> Res<String> {
    let path = dir.join(name);
    std::fs::write(&path, body)?;
    Ok(path.display().to_string())
}

/// Today's shape, holding what view 0 holds.
fn build_one(shape: &Shape, dir: &Path) -> Res<Store> {
    let store = Store::open(dir.join("one.kuzu"))?;
    store.run("CREATE NODE TABLE Symbol(id STRING, name STRING, file STRING, PRIMARY KEY(id))")?;
    store.run("CREATE REL TABLE CALLS(FROM Symbol TO Symbol)")?;
    let mut nodes = String::new();
    let mut rels = String::new();
    for symbol in 0..shape.symbols() {
        let id = plain_id(shape, symbol);
        writeln!(
            nodes,
            "{id},{},{}",
            shape.name(symbol),
            shape.path(symbol / shape.per_file)
        )?;
        for j in 0..shape.calls {
            writeln!(rels, "{id},{}", plain_id(shape, shape.callee(symbol, j)))?;
        }
    }
    let nodes = write_csv(dir, "one-symbols.csv", &nodes)?;
    let rels = write_csv(dir, "one-calls.csv", &rels)?;
    store.run(&format!("COPY Symbol FROM '{nodes}'"))?;
    store.run(&format!("COPY CALLS FROM '{rels}'"))?;
    Ok(store)
}

/// Every view in one graph. Returns the store and its size before the tables that only the
/// `joined` scoping needs were added.
fn build_shared(shape: &Shape, views: &Views, dir: &Path) -> Res<(Store, u64, u64, u64)> {
    let (store, node_rows, rel_rows) = load_shared(shape, views, dir, "shared")?;
    let bytes = store.bytes()?;
    add_joined_tables(shape, views, dir, &store)?;
    Ok((store, bytes, node_rows, rel_rows))
}

/// `Symbol` and `CALLS` for every view, each row with the bits of the views that hold it.
fn load_shared(shape: &Shape, views: &Views, dir: &Path, name: &str) -> Res<(Store, u64, u64)> {
    let store = Store::open(dir.join(format!("{name}.kuzu")))?;
    store.run(
        "CREATE NODE TABLE Symbol(id STRING, name STRING, file STRING, views INT64, PRIMARY KEY(id))",
    )?;
    store.run("CREATE REL TABLE CALLS(FROM Symbol TO Symbol, views INT64)")?;
    let mut nodes = String::new();
    let mut rels = String::new();
    let (mut node_rows, mut rel_rows) = (0u64, 0u64);
    for symbol in 0..shape.symbols() {
        let file = symbol / shape.per_file;
        for version in views.versions_of(file) {
            writeln!(
                nodes,
                "{},{},{},{}",
                versioned_id(shape, symbol, version),
                shape.name(symbol),
                shape.path(file),
                views.mask(file, version)
            )?;
            node_rows += 1;
        }
        for j in 0..shape.calls {
            let callee = shape.callee(symbol, j);
            let callee_file = callee / shape.per_file;
            // One stored call per pair of versions some view holds together.
            let mut pairs: BTreeMap<(u8, u8), i64> = BTreeMap::new();
            for view in 0..shape.views {
                *pairs
                    .entry((views.of(view, file), views.of(view, callee_file)))
                    .or_default() |= 1 << view;
            }
            for ((from, to), mask) in pairs {
                writeln!(
                    rels,
                    "{},{},{mask}",
                    versioned_id(shape, symbol, from),
                    versioned_id(shape, callee, to)
                )?;
                rel_rows += 1;
            }
        }
    }
    let nodes = write_csv(dir, &format!("{name}-symbols.csv"), &nodes)?;
    let rels = write_csv(dir, &format!("{name}-calls.csv"), &rels)?;
    store.run(&format!("COPY Symbol FROM '{nodes}'"))?;
    store.run(&format!("COPY CALLS FROM '{rels}'"))?;
    Ok((store, node_rows, rel_rows))
}

/// The tables only the `joined` scoping needs.
fn add_joined_tables(shape: &Shape, views: &Views, dir: &Path, store: &Store) -> Res<()> {
    store.run("CREATE NODE TABLE View(id INT64, PRIMARY KEY(id))")?;
    store.run("CREATE NODE TABLE FileVer(id STRING, PRIMARY KEY(id))")?;
    store.run("CREATE REL TABLE HOLDS(FROM View TO FileVer)")?;
    store.run("CREATE REL TABLE DEFINES(FROM FileVer TO Symbol)")?;
    let (mut view_rows, mut file_rows, mut holds, mut defines) =
        (String::new(), String::new(), String::new(), String::new());
    for view in 0..shape.views {
        writeln!(view_rows, "{view}")?;
    }
    for file in 0..shape.files {
        for version in views.versions_of(file) {
            let id = file_version_id(shape, file, version);
            writeln!(file_rows, "{id}")?;
            for symbol in file * shape.per_file..(file + 1) * shape.per_file {
                writeln!(defines, "{id},{}", versioned_id(shape, symbol, version))?;
            }
        }
        for view in 0..shape.views {
            writeln!(
                holds,
                "{view},{}",
                file_version_id(shape, file, views.of(view, file))
            )?;
        }
    }
    for (table, name, body) in [
        ("View", "views.csv", &view_rows),
        ("FileVer", "filevers.csv", &file_rows),
        ("HOLDS", "holds.csv", &holds),
        ("DEFINES", "defines.csv", &defines),
    ] {
        let csv = write_csv(dir, name, body)?;
        store.run(&format!("COPY {table} FROM '{csv}'"))?;
    }
    store.run("CHECKPOINT")?;
    Ok(())
}

struct Timing {
    p50: Duration,
    p95: Duration,
    rows: u64,
}

/// Runs one prepared statement once per parameter set and reports the middle and the tail.
fn time_read(store: &Store, cypher: &str, params: &[Vec<(&str, Value)>]) -> Res<Timing> {
    let mut statement = store.conn.prepare(cypher)?;
    let mut took = Vec::with_capacity(params.len());
    let mut rows = 0;
    for set in params {
        let start = Instant::now();
        for row in store.conn.execute(&mut statement, set.clone())? {
            row?;
            rows += 1;
        }
        took.push(start.elapsed());
    }
    took.sort_unstable();
    Ok(Timing {
        p50: took[took.len() / 2],
        p95: took[(took.len() * 95 / 100).min(took.len() - 1)],
        rows,
    })
}

/// The two string columns of every row.
fn pairs(rows: kuzu::QueryResult<'_>) -> Res<Vec<(String, String)>> {
    let mut out = Vec::new();
    for row in rows {
        match row?.as_slice() {
            [Value::String(a), Value::String(b)] => out.push((a.clone(), b.clone())),
            other => return Err(format!("expected two strings, got {other:?}").into()),
        }
    }
    Ok(out)
}

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

fn text(s: String) -> Value {
    Value::String(s)
}

struct Question {
    name: &'static str,
    one: &'static str,
    shared: &'static str,
    joined: &'static str,
    /// How many of the samples this question runs: whole-graph questions run a few times.
    share: usize,
}

const QUESTIONS: &[Question] = &[
    Question {
        name: "symbol by id",
        one: "MATCH (s:Symbol {id: $id}) RETURN s.name",
        shared: "MATCH (s:Symbol {id: $id}) WHERE (s.views & $mask) <> 0 RETURN s.name",
        joined: "MATCH (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(s:Symbol {id: $id}) RETURN s.name",
        share: 1,
    },
    Question {
        name: "symbols by name",
        one: "MATCH (s:Symbol) WHERE s.name = $name RETURN s.id",
        shared: "MATCH (s:Symbol) WHERE s.name = $name AND (s.views & $mask) <> 0 RETURN s.id",
        joined: "MATCH (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(s:Symbol) WHERE s.name = $name RETURN s.id",
        share: 1,
    },
    Question {
        name: "symbols in a file",
        one: "MATCH (s:Symbol) WHERE s.file = $file RETURN s.id",
        shared: "MATCH (s:Symbol) WHERE s.file = $file AND (s.views & $mask) <> 0 RETURN s.id",
        joined: "MATCH (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(s:Symbol) WHERE s.file = $file RETURN s.id",
        share: 1,
    },
    Question {
        name: "callers, one hop",
        one: "MATCH (c:Symbol)-[:CALLS]->(s:Symbol {id: $id}) RETURN c.id",
        shared: "MATCH (c:Symbol)-[r:CALLS]->(s:Symbol {id: $id}) WHERE (r.views & $mask) <> 0 RETURN c.id",
        joined: "MATCH (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(c:Symbol)-[:CALLS]->(s:Symbol {id: $id}) RETURN c.id",
        share: 1,
    },
    Question {
        name: "callees, two hops",
        one: "MATCH (s:Symbol {id: $id})-[:CALLS]->(a:Symbol)-[:CALLS]->(b:Symbol) RETURN DISTINCT b.id",
        shared: "MATCH (s:Symbol {id: $id})-[r1:CALLS]->(a:Symbol)-[r2:CALLS]->(b:Symbol) WHERE (r1.views & $mask) <> 0 AND (r2.views & $mask) <> 0 RETURN DISTINCT b.id",
        joined: "MATCH (s:Symbol {id: $id})-[:CALLS]->(a:Symbol)-[:CALLS]->(b:Symbol), (v:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(a), (v)-[:HOLDS]->(:FileVer)-[:DEFINES]->(b) RETURN DISTINCT b.id",
        share: 1,
    },
    Question {
        name: "most called, whole graph",
        one: "MATCH (:Symbol)-[:CALLS]->(s:Symbol) RETURN s.id, count(*) AS n ORDER BY n DESC LIMIT 10",
        shared: "MATCH (:Symbol)-[r:CALLS]->(s:Symbol) WHERE (r.views & $mask) <> 0 RETURN s.id, count(*) AS n ORDER BY n DESC LIMIT 10",
        joined: "MATCH (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(s:Symbol)<-[:CALLS]-(c:Symbol), (:View {id: $view})-[:HOLDS]->(:FileVer)-[:DEFINES]->(c) RETURN s.id, count(*) AS n ORDER BY n DESC LIMIT 10",
        share: 40,
    },
];

/// The parameters each shape's statement takes for one sampled symbol.
fn params_for(
    shape: &Shape,
    views: &Views,
    view: Option<usize>,
    cypher: &str,
    symbol: usize,
) -> Vec<(&'static str, Value)> {
    let file = symbol / shape.per_file;
    let mut params = Vec::new();
    if cypher.contains("$id") {
        params.push((
            "id",
            text(match view {
                Some(view) => versioned_id(shape, symbol, views.of(view, file)),
                None => plain_id(shape, symbol),
            }),
        ));
    }
    if cypher.contains("$name") {
        params.push(("name", text(shape.name(symbol))));
    }
    if cypher.contains("$file") {
        params.push(("file", text(shape.path(file))));
    }
    if cypher.contains("$mask") {
        params.push(("mask", Value::Int64(1 << view.unwrap_or(0))));
    }
    if cypher.contains("$view") {
        params.push(("view", Value::Int64(view.unwrap_or(0) as i64)));
    }
    params
}

fn reads(shape: &Shape, views: &Views, one: &Store, shared: &Store) -> Res<()> {
    let small = 1;
    let big = shape.views - 1;
    println!("\nReads, milliseconds, p50 / p95 over the samples (rows returned in brackets)");
    println!(
        "{:<26} {:>20} {:>20} {:>20} {:>20}",
        "question", "one checkout", "shared, small view", "shared, big view", "joined, small view"
    );
    for q in QUESTIONS {
        let samples = (shape.samples / q.share).max(3);
        let symbols: Vec<usize> = (0..samples)
            .map(|i| mix(i as u64 * 7919 + 17) as usize % shape.symbols())
            .collect();
        let mut cells = Vec::new();
        for (store, cypher, view) in [
            (one, q.one, None),
            (shared, q.shared, Some(small)),
            (shared, q.shared, Some(big)),
            (shared, q.joined, Some(small)),
        ] {
            let params: Vec<_> = symbols
                .iter()
                .map(|&symbol| params_for(shape, views, view, cypher, symbol))
                .collect();
            let t = time_read(store, cypher, &params)?;
            cells.push(format!("{} / {} [{}]", ms(t.p50), ms(t.p95), t.rows));
        }
        println!(
            "{:<26} {:>20} {:>20} {:>20} {:>20}",
            q.name, cells[0], cells[1], cells[2], cells[3]
        );
    }
    Ok(())
}

/// One file edited in one checkout: today's delete and insert, and the shared graph's
/// "take this view's bit off the old version, add the new version".
fn writes(shape: &Shape, views: &Views, one: &Store, shared: &Store) -> Res<()> {
    let view = 1usize;
    let bit = 1i64 << view;
    let rounds = 20usize;
    let files: Vec<usize> = (0..shape.files)
        .filter(|&file| views.of(view, file) == 0)
        .step_by((shape.files / rounds).max(1))
        .take(rounds)
        .collect();

    let mut one_took = Vec::new();
    let mut shared_took = Vec::new();
    for &file in &files {
        let path = shape.path(file);
        let symbols = file * shape.per_file..(file + 1) * shape.per_file;

        // Today: remember who calls into the file, delete it, insert it, restore the callers.
        let start = Instant::now();
        one.run("BEGIN TRANSACTION")?;
        let mut callers = one.conn.prepare(
            "MATCH (c:Symbol)-[:CALLS]->(s:Symbol) WHERE s.file = $file AND c.file <> $file RETURN c.id, s.id",
        )?;
        let incoming = pairs(
            one.conn
                .execute(&mut callers, vec![("file", text(path.clone()))])?,
        )?;
        let mut delete = one
            .conn
            .prepare("MATCH (s:Symbol) WHERE s.file = $file DETACH DELETE s")?;
        one.conn
            .execute(&mut delete, vec![("file", text(path.clone()))])?;
        let mut node = one
            .conn
            .prepare("CREATE (:Symbol {id: $id, name: $name, file: $file})")?;
        let mut call = one.conn.prepare(
            "MATCH (a:Symbol {id: $from}), (b:Symbol {id: $to}) CREATE (a)-[:CALLS]->(b)",
        )?;
        for symbol in symbols.clone() {
            one.conn.execute(
                &mut node,
                vec![
                    ("id", text(plain_id(shape, symbol))),
                    ("name", text(shape.name(symbol))),
                    ("file", text(path.clone())),
                ],
            )?;
        }
        for symbol in symbols.clone() {
            for j in 0..shape.calls {
                one.conn.execute(
                    &mut call,
                    vec![
                        ("from", text(plain_id(shape, symbol))),
                        ("to", text(plain_id(shape, shape.callee(symbol, j)))),
                    ],
                )?;
            }
        }
        for (from, to) in &incoming {
            one.conn.execute(
                &mut call,
                vec![("from", text(from.clone())), ("to", text(to.clone()))],
            )?;
        }
        one.run("COMMIT")?;
        one_took.push(start.elapsed());

        // Shared: the old version stays for the other views.
        let new_version = 200u8;
        let start = Instant::now();
        shared.run("BEGIN TRANSACTION")?;
        let mut callers = shared.conn.prepare(
            "MATCH (c:Symbol)-[r:CALLS]->(s:Symbol) WHERE s.file = $file AND c.file <> $file AND (r.views & $bit) <> 0 RETURN c.id, s.id",
        )?;
        let incoming = pairs(shared.conn.execute(
            &mut callers,
            vec![("file", text(path.clone())), ("bit", Value::Int64(bit))],
        )?)?;
        for cypher in [
            "MATCH (s:Symbol)-[r:CALLS]->(:Symbol) WHERE s.file = $file AND (r.views & $bit) <> 0 SET r.views = r.views - $bit",
            "MATCH (:Symbol)-[r:CALLS]->(s:Symbol) WHERE s.file = $file AND (r.views & $bit) <> 0 SET r.views = r.views - $bit",
            "MATCH (s:Symbol) WHERE s.file = $file AND (s.views & $bit) <> 0 SET s.views = s.views - $bit",
        ] {
            let mut clear = shared.conn.prepare(cypher)?;
            shared.conn.execute(
                &mut clear,
                vec![("file", text(path.clone())), ("bit", Value::Int64(bit))],
            )?;
        }
        let mut node = shared
            .conn
            .prepare("CREATE (:Symbol {id: $id, name: $name, file: $file, views: $bit})")?;
        let mut call = shared.conn.prepare(
            "MATCH (a:Symbol {id: $from}), (b:Symbol {id: $to}) CREATE (a)-[:CALLS {views: $bit}]->(b)",
        )?;
        for symbol in symbols.clone() {
            shared.conn.execute(
                &mut node,
                vec![
                    ("id", text(versioned_id(shape, symbol, new_version))),
                    ("name", text(shape.name(symbol))),
                    ("file", text(path.clone())),
                    ("bit", Value::Int64(bit)),
                ],
            )?;
        }
        let in_view = |symbol: usize| {
            let f = symbol / shape.per_file;
            let version = if f == file {
                new_version
            } else {
                views.of(view, f)
            };
            versioned_id(shape, symbol, version)
        };
        for symbol in symbols.clone() {
            for j in 0..shape.calls {
                shared.conn.execute(
                    &mut call,
                    vec![
                        ("from", text(in_view(symbol))),
                        ("to", text(in_view(shape.callee(symbol, j)))),
                        ("bit", Value::Int64(bit)),
                    ],
                )?;
            }
        }
        let old = format!("@{}", views.of(view, file));
        let new = format!("@{new_version}");
        for (from, to) in &incoming {
            let to = to
                .strip_suffix(&old)
                .map_or(to.clone(), |stem| format!("{stem}{new}"));
            shared.conn.execute(
                &mut call,
                vec![
                    ("from", text(from.clone())),
                    ("to", text(to)),
                    ("bit", Value::Int64(bit)),
                ],
            )?;
        }
        shared.run("COMMIT")?;
        shared_took.push(start.elapsed());
    }
    one_took.sort_unstable();
    shared_took.sort_unstable();
    println!("\nWrites, milliseconds");
    println!(
        "one file edited ({} symbols), {} rounds, p50: one checkout {}, shared {}",
        shape.per_file,
        files.len(),
        ms(one_took[one_took.len() / 2]),
        ms(shared_took[shared_took.len() / 2])
    );

    // A new worktree at an existing checkout's state: one more bit on everything it holds.
    let new_bit = 1i64 << shape.views;
    let start = Instant::now();
    shared.run("BEGIN TRANSACTION")?;
    for cypher in [
        "MATCH (s:Symbol) WHERE (s.views & 1) <> 0 SET s.views = s.views + $bit",
        "MATCH (:Symbol)-[r:CALLS]->(:Symbol) WHERE (r.views & 1) <> 0 SET r.views = r.views + $bit",
    ] {
        let mut add = shared.conn.prepare(cypher)?;
        shared
            .conn
            .execute(&mut add, vec![("bit", Value::Int64(new_bit))])?;
    }
    shared.run("COMMIT")?;
    println!(
        "a new view added at view 0's state (a bit set on every row it holds): {}",
        ms(start.elapsed())
    );
    Ok(())
}

/// Which version of each file each view holds, by label, as edits move them.
struct Live {
    label: Vec<Vec<String>>,
}

impl Live {
    fn new(shape: &Shape, views: &Views) -> Self {
        let label = (0..shape.views)
            .map(|view| {
                (0..shape.files)
                    .map(|file| views.of(view, file).to_string())
                    .collect()
            })
            .collect();
        Live { label }
    }

    fn id(&self, shape: &Shape, view: usize, symbol: usize) -> String {
        format!(
            "{}@{}",
            plain_id(shape, symbol),
            self.label[view][symbol / shape.per_file]
        )
    }
}

fn count(store: &Store, cypher: &str) -> Res<i64> {
    for row in store.conn.query(cypher)? {
        if let Some(Value::Int64(n)) = row?.first() {
            return Ok(*n);
        }
    }
    Err(format!("no count from: {cypher}").into())
}

/// `view` replaces its version of each of `files` with a new one, labelled `label`: the
/// design's "Writes", steps 1 to 4.
///
/// One file goes in one transaction, row by row. With `bulk` a directory for load files,
/// the new rows are loaded from files after the transaction that lets go of the old ones,
/// which is how the indexer writes a batch today.
fn edit_files(
    shape: &Shape,
    live: &mut Live,
    store: &Store,
    view: usize,
    files: &[usize],
    label: &str,
    bulk: Option<&Path>,
) -> Res<Duration> {
    let bit = 1i64 << view;
    let in_files = files
        .iter()
        .map(|&file| format!("'{}'", shape.path(file)))
        .collect::<Vec<_>>()
        .join(", ");
    let start = Instant::now();
    store.run("BEGIN TRANSACTION")?;

    // 1. The calls that come into these files from the rest of the view.
    let incoming = pairs(store.conn.query(&format!(
        "MATCH (c:Symbol)-[r:CALLS]->(s:Symbol) \
         WHERE s.file IN [{in_files}] AND NOT c.file IN [{in_files}] AND (r.views & {bit}) <> 0 \
         RETURN c.id, s.id"
    ))?)?;

    // 2. The view lets go of the old version. What no view holds any more is deleted.
    for cypher in [
        "MATCH (s:Symbol)-[r:CALLS]->(:Symbol) WHERE s.file IN [FILES] AND (r.views & BIT) <> 0 SET r.views = r.views - BIT",
        "MATCH (:Symbol)-[r:CALLS]->(s:Symbol) WHERE s.file IN [FILES] AND (r.views & BIT) <> 0 SET r.views = r.views - BIT",
        "MATCH (s:Symbol) WHERE s.file IN [FILES] AND (s.views & BIT) <> 0 SET s.views = s.views - BIT",
        "MATCH (s:Symbol)-[r:CALLS]->(:Symbol) WHERE s.file IN [FILES] AND r.views = 0 DELETE r",
        "MATCH (:Symbol)-[r:CALLS]->(s:Symbol) WHERE s.file IN [FILES] AND r.views = 0 DELETE r",
        "MATCH (s:Symbol) WHERE s.file IN [FILES] AND s.views = 0 DETACH DELETE s",
    ] {
        store.run(
            &cypher
                .replace("FILES", &in_files)
                .replace("BIT", &bit.to_string()),
        )?;
    }

    // 3. The new version's rows.
    for &file in files {
        live.label[view][file] = label.to_string();
    }
    let symbols: Vec<usize> = files
        .iter()
        .flat_map(|&file| file * shape.per_file..(file + 1) * shape.per_file)
        .collect();
    // 4, gathered here: its calls as the view resolves them, and the calls into it,
    // pointed at the new rows.
    let mut edges: Vec<(String, String)> = Vec::new();
    for &symbol in &symbols {
        for j in 0..shape.calls {
            edges.push((
                live.id(shape, view, symbol),
                live.id(shape, view, shape.callee(symbol, j)),
            ));
        }
    }
    for (from, to) in incoming {
        let stem = to.rsplit_once('@').map_or(to.as_str(), |(stem, _)| stem);
        edges.push((from, format!("{stem}@{label}")));
    }
    if let Some(dir) = bulk {
        store.run("COMMIT")?;
        let mut nodes = String::new();
        for &symbol in &symbols {
            writeln!(
                nodes,
                "{},{},{},{bit}",
                live.id(shape, view, symbol),
                shape.name(symbol),
                shape.path(symbol / shape.per_file)
            )?;
        }
        let mut rels = String::new();
        for (from, to) in &edges {
            writeln!(rels, "{from},{to},{bit}")?;
        }
        let nodes = write_csv(dir, "chunk-symbols.csv", &nodes)?;
        let rels = write_csv(dir, "chunk-calls.csv", &rels)?;
        store.run(&format!("COPY Symbol FROM '{nodes}'"))?;
        store.run(&format!("COPY CALLS FROM '{rels}'"))?;
        return Ok(start.elapsed());
    }
    for batch in symbols.chunks(1000) {
        let rows = batch
            .iter()
            .map(|&symbol| {
                format!(
                    "{{id: '{}', name: '{}', file: '{}'}}",
                    live.id(shape, view, symbol),
                    shape.name(symbol),
                    shape.path(symbol / shape.per_file)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        store.run(&format!(
            "UNWIND [{rows}] AS n CREATE (:Symbol {{id: n.id, name: n.name, file: n.file, views: {bit}}})"
        ))?;
    }

    // 4. The edges.
    for batch in edges.chunks(2000) {
        let rows = batch
            .iter()
            .map(|(a, b)| format!("{{a: '{a}', b: '{b}'}}"))
            .collect::<Vec<_>>()
            .join(", ");
        store.run(&format!(
            "UNWIND [{rows}] AS p MATCH (x:Symbol {{id: p.a}}), (y:Symbol {{id: p.b}}) \
             CREATE (x)-[:CALLS {{views: {bit}}}]->(y)"
        ))?;
    }
    store.run("COMMIT")?;
    Ok(start.elapsed())
}

/// What a view sees must not change by another view's edits, and an edited view must see
/// as many rows as before: every symbol once, every call once.
fn check_views(shape: &Shape, store: &Store, when: &str) -> Res<()> {
    for view in 0..shape.views {
        let bit = 1i64 << view;
        let symbols = count(
            store,
            &format!("MATCH (s:Symbol) WHERE (s.views & {bit}) <> 0 RETURN count(*)"),
        )?;
        let calls = count(
            store,
            &format!(
                "MATCH (:Symbol)-[r:CALLS]->(:Symbol) WHERE (r.views & {bit}) <> 0 RETURN count(*)"
            ),
        )?;
        let want = (
            shape.symbols() as i64,
            (shape.symbols() * shape.calls) as i64,
        );
        if (symbols, calls) != want {
            return Err(format!(
                "{when}: view {view} sees {symbols} symbols and {calls} calls, expected {} and {}",
                want.0, want.1
            )
            .into());
        }
    }
    Ok(())
}

fn churn(shape: &Shape, views: &Views, dir: &Path, one_bytes: u64) -> Res<()> {
    let mb = |bytes: u64| bytes as f64 / 1_048_576.0;
    let (store, _, _) = load_shared(shape, views, dir, "churn")?;
    let mut live = Live::new(shape, views);
    let before = store.bytes()?;
    let rows_before = count(&store, "MATCH (s:Symbol) RETURN count(*)")?;
    let mut took = Vec::with_capacity(shape.churn);
    for i in 0..shape.churn {
        let view = i % shape.views;
        let file = mix(i as u64 * 7919 + 13) as usize % shape.files;
        took.push(edit_files(
            shape,
            &mut live,
            &store,
            view,
            &[file],
            &format!("c{i}"),
            None,
        )?);
    }
    let after = store.bytes()?;
    check_views(shape, &store, "after the churn")?;
    let rows_after = count(&store, "MATCH (s:Symbol) RETURN count(*)")?;
    took.sort_unstable();
    println!(
        "\nChurn: {} one-file edits spread over {} views",
        shape.churn, shape.views
    );
    println!(
        "size after a checkpoint: {:.1} MB before, {:.1} MB after ({rows_before} symbol rows before, {rows_after} after)",
        mb(before),
        mb(after)
    );
    println!(
        "against one checkout ({:.1} MB): {:.2} times before, {:.2} times after. Bar: under 2 times after",
        mb(one_bytes),
        before as f64 / one_bytes as f64,
        after as f64 / one_bytes as f64
    );
    println!(
        "one edit, p50 {} ms, slowest {} ms",
        ms(took[took.len() / 2]),
        ms(took[took.len() - 1])
    );
    Ok(())
}

fn contend(shape: &Shape, views: &Views, dir: &Path) -> Res<()> {
    let (store, _, _) = load_shared(shape, views, dir, "contend")?;
    let mut live = Live::new(shape, views);
    let big = shape.views - 1;
    let small = 1usize.min(shape.views - 2);
    let mut drained: Vec<usize> = Vec::new();
    let mut n = 0u64;
    while drained.len() < shape.big_changed.min(shape.files) {
        let file = mix(0xC0FFEE + n) as usize % shape.files;
        n += 1;
        if !drained.contains(&file) {
            drained.push(file);
        }
    }
    let mut waits = Vec::new();
    let (mut slowest_chunk, mut slowest_edit) = (Duration::ZERO, Duration::ZERO);
    for (i, chunk) in drained.chunks(100).enumerate() {
        // The edit arrives as the chunk starts: it waits for the chunk, then runs.
        let chunk_took = edit_files(
            shape,
            &mut live,
            &store,
            big,
            chunk,
            &format!("d{i}"),
            Some(dir),
        )?;
        let file = mix(i as u64 * 104_729 + 7) as usize % shape.files;
        let edit_took = edit_files(
            shape,
            &mut live,
            &store,
            small,
            &[file],
            &format!("e{i}"),
            None,
        )?;
        slowest_chunk = slowest_chunk.max(chunk_took);
        slowest_edit = slowest_edit.max(edit_took);
        waits.push(chunk_took + edit_took);
    }
    check_views(shape, &store, "after the drain")?;
    waits.sort_unstable();
    println!(
        "\nContention: view {big} writes {} files in chunks of 100; view {small} has a one-file edit waiting at each chunk",
        drained.len()
    );
    println!(
        "slowest chunk {} ms, slowest edit {} ms",
        ms(slowest_chunk),
        ms(slowest_edit)
    );
    println!(
        "the edit is visible after: p50 {} ms, worst {} ms. Bar: under 5000 ms (store writes only)",
        ms(waits[waits.len() / 2]),
        ms(waits[waits.len() - 1])
    );
    Ok(())
}

fn main() -> Res<()> {
    let shape = Shape::from_args()?;
    let views = Views::new(&shape);
    let dir = tempfile::tempdir()?;
    println!(
        "{} files x {} symbols = {} symbols per checkout, {} calls each; {} views, {} files edited in each, {} in the last",
        shape.files,
        shape.per_file,
        shape.symbols(),
        shape.calls,
        shape.views,
        shape.changed,
        shape.big_changed
    );

    let start = Instant::now();
    let one = build_one(&shape, dir.path())?;
    let one_bytes = one.bytes()?;
    let (shared, shared_bytes, node_rows, rel_rows) = build_shared(&shape, &views, dir.path())?;
    println!("built in {:.1}s", start.elapsed().as_secs_f64());

    let mb = |bytes: u64| bytes as f64 / 1_048_576.0;
    println!("\nSize on disk after a checkpoint");
    println!(
        "one checkout: {:.1} MB ({} symbols, {} calls); one graph per view today: {:.1} MB",
        mb(one_bytes),
        shape.symbols(),
        shape.symbols() * shape.calls,
        mb(one_bytes) * shape.views as f64
    );
    println!(
        "shared, all {} views: {:.1} MB ({node_rows} symbols, {rel_rows} calls)",
        shape.views,
        mb(shared_bytes)
    );

    reads(&shape, &views, &one, &shared)?;
    writes(&shape, &views, &one, &shared)?;
    if shape.churn > 0 {
        churn(&shape, &views, dir.path(), one_bytes)?;
    }
    if shape.contend {
        contend(&shape, &views, dir.path())?;
    }
    Ok(())
}
