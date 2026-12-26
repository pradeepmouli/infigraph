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

/// How long a host is given to answer a question about its list of roots, or
/// to tell one of them to stop: neither waits for anything.
const ANSWER_DEADLINE: Duration = Duration::from_secs(5);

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

/// Stop serving one worktree, and go on serving the others. The second way
/// to stop a root, for when its own endpoint does not answer: the host does
/// for that root what a signal does for all of them. Answers whether the
/// root was served.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub release_root: PathBuf,
}

impl DaemonOp for Release {
    type Reply = bool;
    const KEEPS_ALIVE: bool = false;
    const ACKED: bool = false;
}

/// Whether the host serves one worktree: it is in the host's list, on its
/// way out of it or not. The witness for a worktree whose `watch.lock` was
/// removed from under the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Serves {
    pub served_root: PathBuf,
}

impl DaemonOp for Serves {
    type Reply = bool;
    const KEEPS_ALIVE: bool = false;
    const ACKED: bool = false;
}

/// What a host is asked.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Request {
    Serve(Serve),
    Release(Release),
    Serves(Serves),
}

/// What a host answers: [`Serve`] is done or refused, the other two say yes
/// or no.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Done,
    Is(bool),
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
    ask(
        store_dir,
        &Serve {
            serve_root: root.to_path_buf(),
        },
        SERVE_DEADLINE,
    )
}

/// Ask the live host of the graph in `store_dir` to stop serving `root`:
/// whether it was served. The answer comes once the root has been told, which
/// is before it has gone.
pub fn ask_to_release(store_dir: &Path, root: &Path) -> Result<bool, ControlError> {
    ask(
        store_dir,
        &Release {
            release_root: root.to_path_buf(),
        },
        ANSWER_DEADLINE,
    )
}

/// Ask the live host of the graph in `store_dir` whether it serves `root`.
pub fn serves(store_dir: &Path, root: &Path) -> Result<bool, ControlError> {
    ask(
        store_dir,
        &Serves {
            served_root: root.to_path_buf(),
        },
        ANSWER_DEADLINE,
    )
}

fn ask<O: DaemonOp + Serialize>(
    store_dir: &Path,
    op: &O,
    deadline: Duration,
) -> Result<O::Reply, ControlError>
where
    O::Reply: Send + 'static,
{
    let stream = endpoint(store_dir)
        .connect()
        .map_err(|_| ControlError::NoDaemon)?;
    let asked = std::time::Instant::now();
    exchange(stream, op, || {
        (asked.elapsed() >= deadline).then_some(ControlError::Unresponsive)
    })
}

/// A live daemon that hosts the worktrees of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub pid: u32,
    /// The directory of the graph it hosts.
    pub store_dir: PathBuf,
}

/// The live host of `root`'s repository, whether or not it serves `root`:
/// the holder of [`LOCK`] in the place the repository's worktrees share.
/// Found by the repository's layout and not by `[graph] shared_worktrees`: a
/// host keeps the place it started with, and the setting can have changed
/// under it. Reads two files and takes no lock.
pub fn host_at(root: &Path) -> Option<Host> {
    let store_dir = crate::place::shared_place_of(root)?;
    let lock = lock_path(&store_dir);
    if !crate::lockfile::is_held(&lock) {
        return None;
    }
    let pid = crate::lockfile::read_holder(&lock)?.pid;
    Some(Host { pid, store_dir })
}

/// The host that serves `root`: `None` for a root with a daemon of its own,
/// and for one nobody serves. The root's `watch.lock` naming the host says
/// so; where the lock does not (its file can be removed from under a live
/// host), the host is asked.
pub fn host_of(root: &Path) -> Option<Host> {
    let host = host_at(root)?;
    let watch_lock = root.join(".infigraph").join("watch.lock");
    let by_lock = crate::lockfile::is_held(&watch_lock)
        && crate::lockfile::read_holder(&watch_lock).is_some_and(|holder| holder.pid == host.pid);
    let served = by_lock
        || matches!(
            serves(&host.store_dir, &crate::project::canonicalize_lenient(root)),
            Ok(true)
        );
    served.then_some(host)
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
    /// Listen for [`Request`]s on the endpoint of `store_dir`, which the
    /// caller holds [`LOCK`] for: binding takes the name over from whoever
    /// had it, and the lock is what says nobody live does.
    ///
    /// `answer` does what one request asks and returns once it is done, or
    /// says why it is not.
    pub fn start(
        store_dir: &Path,
        answer: impl Fn(&Request) -> Result<Answer, String> + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        const POLL: Duration = Duration::from_millis(200);
        let endpoint = endpoint(store_dir);
        let listener = endpoint.bind()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let answer = Arc::new(answer);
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
                    let answer = Arc::clone(&answer);
                    let _ = std::thread::Builder::new()
                        .name("daemon-host-request".into())
                        .spawn(move || {
                            let answered = match read_len_prefixed(&mut stream) {
                                Ok(Some(body)) => match serde_json::from_slice::<Request>(&body) {
                                    Ok(request) => answer(&request),
                                    Err(e) => Err(format!("not a request a host knows: {e}")),
                                },
                                // A liveness probe: connected and left.
                                Ok(None) => return,
                                Err(e) => Err(format!("{e:#}")),
                            };
                            let _ = match answered {
                                Ok(Answer::Done) => write_reply(&mut stream, &OpReply::Ok(())),
                                Ok(Answer::Is(yes)) => write_reply(&mut stream, &OpReply::Ok(yes)),
                                Err(why) => write_reply(&mut stream, &OpReply::<()>::Err(why)),
                            };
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
        let listener = Listener::start(&store, move |request| {
            let (what, root, answer) = match request {
                Request::Serve(serve) => ("serve", serve.serve_root.clone(), Answer::Done),
                Request::Release(release) => {
                    ("release", release.release_root.clone(), Answer::Is(true))
                }
                Request::Serves(asked) => ("serves", asked.served_root.clone(), Answer::Is(false)),
            };
            record.lock().unwrap().push((what, root.clone()));
            if root.ends_with("refused") {
                Err("not a worktree of this repository".to_string())
            } else {
                Ok(answer)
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
        assert!(
            ask_to_release(&store, Path::new("/somewhere/linked")).expect("the host lets it go")
        );
        assert!(!serves(&store, Path::new("/somewhere/linked")).expect("the host answers"));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("serve", PathBuf::from("/somewhere/linked")),
                ("serve", PathBuf::from("/somewhere/refused")),
                ("release", PathBuf::from("/somewhere/linked")),
                ("serves", PathBuf::from("/somewhere/linked")),
            ]
        );

        listener.stop();
        assert!(matches!(
            ask_to_serve(&store, Path::new("/somewhere/linked")),
            Err(ControlError::NoDaemon)
        ));
    }

    #[test]
    fn a_root_with_no_host_has_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".infigraph")).unwrap();
        assert_eq!(host_of(dir.path()), None);
    }
}
