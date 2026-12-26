//! One writer `Database` per graph file in a process.
//!
//! lbug refuses a second one, and a second one was never safe: it cannot see
//! the first's uncommitted WAL (#149) and has a fold gate of its own. A
//! writer open therefore returns the [`GraphStore`] this process already
//! holds, if it holds one.
//!
//! No lock is held across an open: [`GraphStore::open`] waits for the
//! project's write lock, which a caller of this may already hold. Two threads
//! opening an unheld graph at once can therefore still race, and the loser
//! gets lbug's refusal, which is classified as contention and retried.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use anyhow::Result;

use super::store::GraphStore;
use crate::project::{path_identity, PathIdentity};

/// Weak, so the last holder to let go still closes the file.
struct Held {
    /// The file the store opened. A wipe or a rebuild swap leaves another
    /// one at the same path. `None` where there is no identity to compare,
    /// and where an open file cannot be replaced either.
    file: Option<PathIdentity>,
    store: Weak<GraphStore>,
}

static WRITERS: LazyLock<Mutex<HashMap<PathBuf, Held>>> = LazyLock::new(Mutex::default);

/// The graph is open in this process on a handle its holders are letting go of
/// ([`GraphStore::retire`]). Nothing is wrong with the file, and nothing to do but come
/// back: the file closes when the last of them has dropped it, and the next open is a
/// fresh one. Said at once, because opening anyway would be a second `Database` on the
/// file, which lbug refuses only after the open has been retried for seconds.
#[derive(Debug)]
pub struct HeldRetired {
    pub graph: PathBuf,
}

impl std::fmt::Display for HeldRetired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the graph at {} is open in this process on a handle that is being let go; it \
             reopens once every worktree's coordinator has dropped it",
            self.graph.display()
        )
    }
}

impl std::error::Error for HeldRetired {}

/// Whether `err` is, or wraps, a [`HeldRetired`].
pub fn is_held_retired(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<HeldRetired>())
}

/// The writer store for the graph at `path`, opened if none is live.
pub(super) fn open_writer(path: &Path) -> Result<Arc<GraphStore>> {
    match live(path) {
        Some(store) if store.is_retired() => {
            return Err(anyhow::Error::new(HeldRetired {
                graph: path.to_path_buf(),
            }))
        }
        Some(store) => return Ok(store),
        None => {}
    }
    let store = Arc::new(GraphStore::open(path)?);
    // The file exists now, whatever it did before the open.
    if let Ok(key) = path.canonicalize() {
        let held = Held {
            file: path_identity(&key),
            store: Arc::downgrade(&store),
        };
        writers().insert(key, held);
    }
    Ok(store)
}

fn live(path: &Path) -> Option<Arc<GraphStore>> {
    let key = path.canonicalize().ok()?;
    let file = path_identity(&key);
    let mut writers = writers();
    writers.retain(|_, held| held.store.strong_count() > 0);
    let held = writers.get(&key)?;
    (held.file == file).then(|| held.store.upgrade()).flatten()
}

fn writers() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Held>> {
    // Entries are inserted whole, so a poisoned map is still a good one.
    WRITERS.lock().unwrap_or_else(PoisonError::into_inner)
}
