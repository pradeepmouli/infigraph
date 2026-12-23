//! `[index] max_background_jobs`: how many heavy background jobs run at once
//! on a machine, across every project. Through real processes: a real daemon,
//! real edits, the real `infigraph index` and `infigraph doctor`, and a cap of
//! one whose only slot this test holds itself, standing in for another
//! project's daemon at work.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use support::{assert_ok, eventually, run, start_daemon, stdout};

const BUDGET: Duration = Duration::from_secs(50);

fn doctor(root: &Path, home: &Path) -> String {
    let out = run(root, home, "daemon", &["doctor"]);
    format!("{}{}", stdout(&out), String::from_utf8_lossy(&out.stderr))
}

fn finds(root: &Path, home: &Path, name: &str) -> bool {
    let query = format!("MATCH (s:Symbol) WHERE s.name = '{name}' RETURN s.id");
    let out = run(root, home, "daemon", &["query", &query]);
    stdout(&out).contains(&format!("::{name}"))
}

#[test]
fn an_edit_waits_for_the_machines_slot_and_a_client_waits_less() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let home = home.path().canonicalize().unwrap();
    std::fs::write(root.join("first.py"), "def first_one():\n    pass\n").unwrap();

    // One job at a time on this "machine" (the scratch HOME).
    let user_dir = home.join(".infigraph");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::write(
        user_dir.join("config.toml"),
        "[index]\nmax_background_jobs = 1\n",
    )
    .unwrap();

    let _daemon = start_daemon(&root, &home);
    let index = run(&root, &home, "daemon", &["index", "--no-embed"]);
    assert_ok(&index, "the first index");
    assert!(finds(&root, &home, "first_one"));

    // Another project's daemon is at work: the one slot is taken.
    let pool = infigraph_core::slots::SlotPool::new(user_dir.join("job-slots"), 1);
    let mut other = None;
    assert!(
        eventually(BUDGET, || {
            other = pool.try_claim().unwrap();
            other.is_some()
        }),
        "the daemon never gave its slot back"
    );

    // The edit is seen, waits, and says so; the graph still answers.
    let edited = Instant::now();
    std::fs::write(root.join("second.py"), "def second_one():\n    pass\n").unwrap();
    let key = infigraph_core::degraded::JOB_WAITING_FOR_SLOT;
    assert!(
        eventually(BUDGET, || doctor(&root, &home).contains(key)),
        "the daemon is not reported as waiting for a slot:\n{}",
        doctor(&root, &home)
    );
    assert!(
        !finds(&root, &home, "second_one"),
        "an edit was indexed without a slot"
    );
    assert!(finds(&root, &home, "first_one"));
    assert!(
        edited.elapsed() < Duration::from_secs(55),
        "too slow a machine to tell a wait from its limit"
    );

    // The other project is done: the edit lands, and nothing is waiting.
    drop(other.take());
    assert!(
        eventually(BUDGET, || finds(&root, &home, "second_one")),
        "the edit was not indexed once the slot was free"
    );
    assert!(
        eventually(BUDGET, || !doctor(&root, &home).contains(key)),
        "still reported as waiting:\n{}",
        doctor(&root, &home)
    );

    // The drains of an index a client waits for are held too, and give up
    // sooner: two or three of them must fit in the client's own patience.
    assert!(eventually(BUDGET, || {
        other = pool.try_claim().unwrap();
        other.is_some()
    }));
    std::fs::write(root.join("third.py"), "def third_one():\n    pass\n").unwrap();
    let asked = Instant::now();
    let index = run(&root, &home, "daemon", &["index", "--no-embed"]);
    assert_ok(&index, "an index with every slot taken");
    assert!(finds(&root, &home, "third_one"));
    let took = asked.elapsed();
    assert!(took >= Duration::from_secs(20), "it was not held: {took:?}");
    assert!(took < Duration::from_secs(120), "held for {took:?}");
    drop(other);
}
