//! Client-side `QueryExec` that runs queries on the daemon's read service.
//!
//! Deliberately implements the same trait `LocalExec` does, so `GraphQuery`
//! -- and therefore every read query in the codebase -- runs unchanged over
//! either. Re-implementing those queries for a remote backend would
//! duplicate all 1045 lines of them.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::daemon::read_protocol::{collect_rows, write_request, ReadRequest, Store};
use crate::graph::query_exec::QueryExec;

/// How many rows the service batches into one frame. Chunking is what keeps
/// a large result off one enormous allocation on both sides; the exact size
/// is not load-bearing.
const CHUNK_SIZE: usize = 1024;

pub struct RemoteExec {
    root: PathBuf,
    store: Store,
    /// Hold a lease on the daemon while a query runs. Off only for an
    /// observer (`ObservedGraph`), which must not keep a daemon alive.
    leases: bool,
}

impl RemoteExec {
    /// Read the code graph for `root` through its daemon.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            store: Store::Graph,
            leases: true,
        }
    }

    /// Read the code graph for `root` through its daemon without leasing it,
    /// like `query_status`: a read still counts as activity on the daemon's
    /// idle clock, and a daemon that exits mid-read is a failed read.
    /// The root whose daemon this reads through.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn observer(root: &Path) -> Self {
        Self {
            leases: false,
            ..Self::new(root)
        }
    }

    /// Read the document store for `root` through its daemon without leasing
    /// it: the observer's view of documents (see [`RemoteExec::observer`]).
    pub fn docs_observer(root: &Path) -> Self {
        Self {
            leases: false,
            ..Self::for_docs(root)
        }
    }

    /// Read the document store for `root` through its daemon. `search` with
    /// `scope='all'` touches both stores in one call.
    pub fn for_docs(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            store: Store::Docs,
            leases: true,
        }
    }
}

impl RemoteExec {
    /// One request/response round trip.
    fn attempt(&self, cypher: &str) -> Result<Vec<Vec<String>>> {
        let mut stream = crate::daemon::read_endpoint::connect_allowing_for_startup(&self.root)?;
        write_request(
            &mut stream,
            &ReadRequest {
                store: self.store,
                query: cypher.to_string(),
                params: vec![],
                chunk_size: CHUNK_SIZE,
            },
        )?;
        collect_rows(&mut stream)
    }

    fn daemon_is_alive(&self) -> bool {
        crate::daemon::lifecycle::daemon_is_alive(&self.root.join(".infigraph").join("watch.lock"))
    }
}

impl QueryExec for RemoteExec {
    fn query_rows(&self, cypher: &str) -> Result<Vec<Vec<String>>> {
        let _use = self
            .leases
            .then(|| crate::daemon::lease::in_use(&self.root));
        // Two distinct startup windows, both bounded by the same grace and
        // both gated on a daemon actually being alive: not yet listening
        // (handled in `connect_allowing_for_startup`), and listening but
        // with no graph open yet, which the endpoint binding before the
        // language-registry build makes reachable.
        let deadline =
            std::time::Instant::now() + crate::daemon::read_endpoint::DAEMON_STARTUP_GRACE;
        loop {
            let result = self.attempt(cypher);
            let retry = match &result {
                Err(e) => {
                    e.to_string()
                        .contains(crate::daemon::read_service::NOT_READY)
                        && std::time::Instant::now() < deadline
                        && self.daemon_is_alive()
                }
                Ok(_) => false,
            };
            if !retry {
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
