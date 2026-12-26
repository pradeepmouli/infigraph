//! One daemon process for the worktrees of a repository that share a graph.
//!
//! A daemon serves the root it was started for. Where the worktrees of a
//! repository keep one graph (`[graph] shared_worktrees`), one process has to
//! write it for all of them: one `Database` per file. That process is the
//! repository's host. It holds [`LOCK`] in the graph's directory for its
//! whole life and listens on an endpoint named for that directory.
//!
//! Nothing a client does changes. A client still asks whether its own root's
//! `watch.lock` is held, and still starts `infigraph daemon` in its root when
//! it is not. The daemon it starts settles the rest: if the repository has no
//! host it becomes one, and if it has, it asks that host to serve its root
//! ([`ask_to_serve`]) and exits.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::control::{exchange, ControlError};
use super::read_endpoint::ReadEndpoint;
use super::read_protocol::{read_len_prefixed, write_reply, DaemonOp, OpReply};

/// The host's lock, beside the graph it writes.
pub const LOCK: &str = "daemon.lock";

/// A host's refusal once it has stopped taking roots on. Whoever asked tries
/// for the lock again: the host is on its way out.
pub const EXITING: &str = "this repository's daemon is exiting";

/// How long a host is given to start serving one more root and say so. The
/// answer comes once the root's `watch.lock` is held, which is before its
/// coordinator has opened anything.
const SERVE_DEADLINE: Duration = Duration::from_secs(30);

/// Serve one more worktree of the host's repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Serve {
    pub serve_root: PathBuf,
}

impl DaemonOp for Serve {
    type Reply = ();
    // The root's own coordinator counts its own use.
    const KEEPS_ALIVE: bool = false;
    const ACKED: bool = false;
}

/// The host's lock for the graph in `store_dir`.
pub fn lock_path(store_dir: &Path) -> PathBuf {
    store_dir.join(LOCK)
}

fn endpoint(store_dir: &Path) -> ReadEndpoint {
    // Named for the directory, as a root's endpoint is named for the root:
    // no worktree's root is this path, so the two never meet.
    ReadEndpoint::for_root(store_dir)
}

/// Ask the live host of the graph in `store_dir` to serve `root`. `Ok` once
/// the host holds `root`'s `watch.lock`.
pub fn ask_to_serve(store_dir: &Path, root: &Path) -> Result<(), ControlError> {
    let stream = endpoint(store_dir)
        .connect()
        .map_err(|_| ControlError::NoDaemon)?;
    let asked = std::time::Instant::now();
    exchange(
        stream,
        &Serve {
            serve_root: root.to_path_buf(),
        },
        || (asked.elapsed() >= SERVE_DEADLINE).then_some(ControlError::Unresponsive),
    )
}

/// Continue this process's log in `daemon.log` beside the graph. A daemon is
/// started with its log in the worktree it was started for, and a host
/// outlives that worktree's part in it. Only a log that is a file is moved:
/// a terminal or a pipe has a reader, who keeps it.
pub fn log_beside(store_dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `stat` is plain data, filled in by `fstat` on a descriptor
        // this process owns.
        let is_file = unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            libc::fstat(2, &mut stat) == 0 && (stat.st_mode & libc::S_IFMT) == libc::S_IFREG
        };
        if !is_file {
            return;
        }
        let log = store_dir.join("daemon.log");
        crate::logrotate::rotate_if_over(&log, 10 * 1024 * 1024);
        let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
        else {
            return;
        };
        eprintln!(
            "[daemon-start] pid={} hosts every worktree of this repository; its log continues \
             in {}",
            std::process::id(),
            log.display()
        );
        // SAFETY: both descriptors are open, and `dup2` leaves `file`'s own
        // to be closed when it drops.
        unsafe {
            libc::dup2(file.as_raw_fd(), 2);
        }
    }
    #[cfg(not(unix))]
    let _ = store_dir;
}

/// The host's listener: one thread that accepts, and one per request.
pub struct Listener {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    endpoint: ReadEndpoint,
}

impl Listener {
    /// Listen for [`Serve`] requests on the endpoint of `store_dir`, which
    /// the caller holds [`LOCK`] for: binding takes the name over from
    /// whoever had it, and the lock is what says nobody live does.
    ///
    /// `serve` starts serving a root and returns once it is served, or says
    /// why it is not.
    pub fn start(
        store_dir: &Path,
        serve: impl Fn(&Path) -> Result<(), String> + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        const POLL: Duration = Duration::from_millis(200);
        let endpoint = endpoint(store_dir);
        let listener = endpoint.bind()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let serve = Arc::new(serve);
        let thread = std::thread::Builder::new()
            .name("daemon-host".into())
            .spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let mut stream = match listener.accept_timeout(POLL) {
                        Ok(Some(stream)) => stream,
                        Ok(None) => continue,
                        // Not a wait the loop can spin on.
                        Err(_) => {
                            std::thread::sleep(POLL);
                            continue;
                        }
                    };
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    // Each on a thread of its own: a client that connects and
                    // says nothing holds up neither the next one nor the stop.
                    let serve = Arc::clone(&serve);
                    let _ = std::thread::Builder::new()
                        .name("daemon-host-request".into())
                        .spawn(move || {
                            let reply = match read_len_prefixed(&mut stream) {
                                Ok(Some(body)) => match serde_json::from_slice::<Serve>(&body) {
                                    Ok(request) => match serve(&request.serve_root) {
                                        Ok(()) => OpReply::Ok(()),
                                        Err(why) => OpReply::Err(why),
                                    },
                                    Err(e) => {
                                        OpReply::Err(format!("not a request a host knows: {e}"))
                                    }
                                },
                                // A liveness probe: connected and left.
                                Ok(None) => return,
                                Err(e) => OpReply::Err(format!("{e:#}")),
                            };
                            let _ = write_reply(&mut stream, &reply);
                        });
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
            endpoint,
        })
    }

    /// Stop listening and give the name back.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A named pipe's `accept` cannot time out
        // (`ReadListener::accept_timeout`): a connection of our own is what
        // wakes it to see the flag.
        #[cfg(not(unix))]
        if self.thread.is_some() {
            let _ = self.endpoint.connect();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.endpoint.unlink();
    }

    /// Remove the endpoint's name without stopping the thread, for an exit
    /// that runs no destructors.
    pub fn unlink(store_dir: &Path) {
        endpoint(store_dir).unlink();
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.shut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_asked_to_serve_a_root_and_answers() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        let listener = Listener::start(&store, move |root| {
            record.lock().unwrap().push(root.to_path_buf());
            if root.ends_with("refused") {
                Err("not a worktree of this repository".to_string())
            } else {
                Ok(())
            }
        })
        .unwrap();

        ask_to_serve(&store, Path::new("/somewhere/linked")).expect("the host serves it");
        let refused =
            ask_to_serve(&store, Path::new("/somewhere/refused")).expect_err("the host said no");
        assert!(
            matches!(&refused, ControlError::Refused(why) if why.contains("not a worktree")),
            "{refused:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), 2);

        listener.stop();
        assert!(matches!(
            ask_to_serve(&store, Path::new("/somewhere/linked")),
            Err(ControlError::NoDaemon)
        ));
    }
}
