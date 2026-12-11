//! One process, one writer `Database` per graph file. lbug refuses a second,
//! and long-lived holders (the in-process watcher) are the normal case, so a
//! later writer open has to get the handle that is already there.

use infigraph_core::graph::{self, KuzuBackend};
use std::sync::Arc;

#[test]
fn a_second_writer_open_shares_the_live_database() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(graph::names::STEM);

    let first = KuzuBackend::open(&path).unwrap();
    let second = KuzuBackend::open(&path).expect("a held graph must still open");

    assert!(Arc::ptr_eq(&first.store(), &second.store()));
}

#[test]
fn a_handle_nobody_holds_is_not_kept_open() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(graph::names::STEM);

    let weak = Arc::downgrade(&KuzuBackend::open(&path).unwrap().store());

    assert!(weak.upgrade().is_none());
}

/// A wipe or a rebuild swap leaves a different file at the same path. The
/// handle on the old one must not be handed out for it.
#[cfg(unix)]
#[test]
fn a_replaced_file_is_not_served_by_the_old_handle() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(graph::names::STEM);

    let first = KuzuBackend::open(&path).unwrap();
    std::fs::rename(&path, dir.path().join("moved-away")).unwrap();

    // lbug may refuse the new file while the old one is held; what it must
    // not do is answer with the old handle.
    if let Ok(second) = KuzuBackend::open(&path) {
        assert!(!Arc::ptr_eq(&first.store(), &second.store()));
    }
}
