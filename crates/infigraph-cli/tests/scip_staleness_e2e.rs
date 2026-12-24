//! The daemon re-runs an indexer only when that indexer's files changed.
//!
//! A real daemon, a Python and a Go file, and a fake `scip-python` and
//! `scip-go` that count their runs and write an index defining their file's one
//! function. The staleness check runs every second at a threshold of 2
//! generations, so two changes to the graph are enough to be looked at; what
//! each indexer has read, not how often the graph was written, decides who
//! runs.

#![cfg(unix)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use support::{assert_ok, eventually, run, Daemon};

/// One length-delimited protobuf field.
fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![number << 3 | 2, u8::try_from(bytes.len()).unwrap()];
    assert!(bytes.len() < 128, "one-byte lengths only");
    out.extend_from_slice(bytes);
    out
}

/// A SCIP index with one document that defines `name` on its first line.
fn index_defining(file: &str, name: &str, column: u8) -> Vec<u8> {
    let symbol = format!("t . p 1 {name}().");
    let mut occurrence = field(1, &[0, column, column + 1]); // range
    occurrence.extend(field(2, symbol.as_bytes()));
    occurrence.extend([3 << 3, 1]); // symbol_roles = Definition
    let mut document = field(1, file.as_bytes());
    document.extend(field(2, &occurrence));
    document.extend(field(3, &field(1, symbol.as_bytes())));
    field(2, &document)
}

/// An indexer that logs its run and copies `index` to the path after `flag`.
fn fake_indexer(home: &Path, name: &str, flag: &str, index: &[u8]) {
    let bin = home.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let source = home.join(format!("{name}.index"));
    std::fs::write(&source, index).unwrap();
    let script = bin.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             echo run >> '{runs}'\n\
             while [ $# -gt 0 ]; do\n\
             \x20 if [ \"$1\" = \"{flag}\" ]; then cp '{source}' \"$2\"; fi\n\
             \x20 shift\n\
             done\n",
            runs = home.join(format!("{name}.runs")).display(),
            source = source.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn runs(home: &Path, name: &str) -> usize {
    std::fs::read_to_string(home.join(format!("{name}.runs")))
        .unwrap_or_default()
        .lines()
        .count()
}

/// The CLI with enrichment on, the fakes first on PATH, and an eager check.
fn enriching(root: &Path, home: &Path) -> Command {
    let path = std::env::join_paths(std::iter::once(home.join("fakebin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_infigraph"));
    command
        .current_dir(root)
        .env("PATH", path)
        .env("HOME", home)
        .env(infigraph_core::BACKEND_ENV, infigraph_core::DAEMON_BACKEND)
        .env("INFIGRAPH_SCIP_INDEX_STALENESS_THRESHOLD", "2")
        .env("INFIGRAPH_SCIP_INDEX_STALENESS_CHECK_SECS", "1")
        .env("INFIGRAPH_SCIP_START_GRACE_SECS", "0")
        .env_remove(infigraph_core::scip_switch::enabled_env_name())
        .env_remove("INFIGRAPH_WATCH_DAEMON")
        .env_remove("INFIGRAPH_DOCS_ENABLED");
    command
}

fn ledger_digests(root: &Path) -> usize {
    infigraph_core::scip::ledger_entries(&root.join(".infigraph"))
        .unwrap_or_default()
        .iter()
        .filter(|e| e.input_digest.is_some())
        .count()
}

/// What the daemon's graph holds for `file`: its content hash, as printed.
fn indexed_hash(root: &Path, home: &Path, file: &str) -> String {
    let query = format!("MATCH (m:Module) WHERE m.file = '{file}' RETURN m.content_hash");
    let out = run(
        root,
        home,
        infigraph_core::DAEMON_BACKEND,
        &["query", &query],
    );
    assert_ok(&out, "query");
    support::stdout(&out)
}

/// Writes new content and waits until the graph has it, so that this content
/// was indexed and not folded into the next write.
fn edit(root: &Path, home: &Path, file: &str, content: &str) {
    let before = indexed_hash(root, home, file);
    std::fs::write(root.join(file), content).unwrap();
    assert!(
        eventually(Duration::from_secs(60), || {
            indexed_hash(root, home, file) != before
        }),
        "{file} was never indexed"
    );
}

const PY: &str = "def hello():\n    pass\n";
const GO: &str = "package p; func Serve() {}\n\nvar x = 1\n";

#[test]
fn the_daemon_runs_only_the_indexers_whose_files_changed() {
    // Not `tempdir()`: its name starts with a dot, and the watcher ignores
    // everything under such a directory.
    let project = tempfile::Builder::new()
        .prefix("scip-staleness-")
        .tempdir()
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (root, h) = (project.path(), home.path());
    std::fs::write(root.join("hello.py"), PY).unwrap();
    std::fs::write(root.join("serve.go"), GO).unwrap();
    fake_indexer(
        h,
        "scip-python",
        "--output",
        &index_defining("hello.py", "hello", 4),
    );
    fake_indexer(h, "scip-go", "-o", &index_defining("serve.go", "Serve", 16));
    assert_ok(
        &run(
            root,
            h,
            infigraph_core::LOCAL_BACKEND,
            &["index", "--no-embed"],
        ),
        "bootstrap index",
    );
    let log = h.join("daemon.err");
    let _daemon = Daemon(
        enriching(root, h)
            .args(["daemon", "--debounce", "50"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    assert!(
        infigraph_core::daemon::lifecycle::wait_for_daemon_ready(
            &root.join(".infigraph").join("watch.lock"),
            Duration::from_secs(30)
        ),
        "the daemon never took watch.lock"
    );
    let said = || std::fs::read_to_string(&log).unwrap_or_default();
    let counts = || (runs(h, "scip-python"), runs(h, "scip-go"));

    // The rebuild enriches both, and both leave a record of their inputs.
    assert_ok(
        &enriching(root, h)
            .args(["index", "--full", "--no-embed"])
            .output()
            .unwrap(),
        "index --full through the daemon",
    );
    assert!(
        eventually(Duration::from_secs(90), || ledger_digests(root) == 2),
        "both imports should record what they read; runs {:?}, log:\n{}",
        counts(),
        said()
    );
    assert_eq!(counts(), (1, 1), "log:\n{}", said());

    // The same bytes, written again, never reach the graph (an unchanged file
    // is not rewritten), so no indexer is asked to run.
    std::fs::write(root.join("hello.py"), PY).unwrap();
    std::fs::write(root.join("serve.go"), GO).unwrap();

    // What makes the daemon look is the graph moving, and a file neither
    // indexer reads moves it as well as any: two real changes to a YAML file
    // (no indexer serves it) are two generations, the threshold. It looks, and
    // finds that nothing either indexer read has changed. Each `edit` waits
    // until the graph holds its content, which leaves the quiet the check
    // needs: the daemon does not look while writes keep coming.
    let nothing = "no indexer's files changed";
    for n in 0..2 {
        edit(root, h, "settings.yaml", &format!("key: {n}\n"));
    }
    assert!(
        eventually(Duration::from_secs(60), || said().contains(nothing)),
        "never looked; log:\n{}",
        said()
    );
    assert_eq!(counts(), (1, 1), "log:\n{}", said());

    // A Python edit runs the Python indexer, and only that one.
    for n in 0..2 {
        edit(root, h, "hello.py", &format!("{PY}\n# {n}\n"));
    }
    assert!(
        eventually(Duration::from_secs(60), || runs(h, "scip-python") > 1),
        "the edit was never enriched; log:\n{}",
        said()
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(runs(h, "scip-go"), 1, "log:\n{}", said());

    // Edited and put back: the content is what scip-go last read, but the
    // graph lost what it added. It runs again, and its byte-identical output is
    // imported rather than skipped.
    edit(root, h, "serve.go", "package p; func Serve() {}\n");
    edit(root, h, "serve.go", GO);
    assert!(
        eventually(Duration::from_secs(60), || runs(h, "scip-go") > 1),
        "the lost enrichment was never put back; log:\n{}",
        said()
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_ok(
        &run(root, h, "daemon", &["daemon-stop", "--wait"]),
        "daemon-stop --wait",
    );
    let store = infigraph_core::graph::GraphStore::open(
        &root
            .join(".infigraph")
            .join(infigraph_core::graph::names::STEM),
    )
    .unwrap();
    let conn = store.connection().unwrap();
    let enriched: Vec<String> = conn
        .query("MATCH (s:Symbol) WHERE s.scip_id <> '' RETURN DISTINCT s.file ORDER BY s.file")
        .unwrap()
        .map(|row| row[0].to_string())
        .collect();
    assert_eq!(enriched, ["hello.py", "serve.go"], "log:\n{}", said());
}
