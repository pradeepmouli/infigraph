//! Where a project's graph lives.
//!
//! A checkout has two kinds of files under `.infigraph`. Some belong to the
//! checkout: its config, its dirty set, its vectors, its logs, its
//! `watch.lock`. The rest belong to the graph: the graph file, its log, its
//! locks, the sentinels and notes beside it, `index.lock`. With
//! `[graph] shared_worktrees` on, the worktrees of one git repository keep
//! the second kind in one place, `<git common dir>/infigraph`, and each
//! worktree is a view of the one graph there. With it off, which is the
//! default, both kinds are in `<root>/.infigraph`, as they always were.
//!
//! [`StorePlace::of`] is the one answer to "where is this root's graph".
//! Nothing else joins `.infigraph` to a root to find the graph.
//!
//! A place is shared for a process that opens the graph itself, for one that
//! routes through a daemon, and for the daemon that hosts the repository's
//! worktrees on the one graph ([`this_process_hosts`]). A process that serves
//! one root to others, an in-process watcher, keeps that root's own graph.

use std::path::{Path, PathBuf};

use crate::project::canonicalize_lenient;
use crate::settings_file::ConfigScope;

/// The directory under the git common dir that holds a shared graph.
pub const SHARED_DIR: &str = "infigraph";

/// Where the graph of one root lives, and whether other roots share it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePlace {
    dir: PathBuf,
    shared: bool,
}

impl StorePlace {
    /// The place of `root`'s graph, as the settings and the root's git
    /// layout have it now.
    ///
    /// Shared only when all of these hold: `[graph] shared_worktrees` is on
    /// for the repository (read from the main worktree's config, so one
    /// repository has one answer; from the user layer for a bare one), `root`
    /// is itself the root of a git worktree, and this process opens graphs
    /// itself. Asks no subprocess: git's layout is read from `.git`.
    pub fn of(root: &Path) -> StorePlace {
        // A root that shares nothing keeps the path it was given, spelled as
        // it was given: with the setting off this is `<root>/.infigraph` to
        // the letter, as it was before there was a setting.
        if !opens_graphs_itself() {
            return StorePlace::private(root);
        }
        let Some(layout) = GitLayout::of(&canonicalize_lenient(root)) else {
            return StorePlace::private(root);
        };
        let dir = layout.common_dir.join(SHARED_DIR);
        // A host keeps the place it started with: its coordinators hold that
        // graph open, and a setting turned off under them must not send their
        // next lock or reopen somewhere else.
        if hosted_place().as_deref() != Some(dir.as_path()) && !sharing_is_on(&layout) {
            return StorePlace::private(root);
        }
        StorePlace { dir, shared: true }
    }

    /// `<root>/.infigraph`: the place of a root that shares nothing.
    pub fn private(root: &Path) -> StorePlace {
        StorePlace {
            dir: root.join(".infigraph"),
            shared: false,
        }
    }

    /// The directory that holds the graph and what belongs to it.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The graph file.
    pub fn graph(&self) -> PathBuf {
        crate::graph::names::live(&self.dir)
    }

    /// Whether other worktrees keep their graph here too.
    pub fn is_shared(&self) -> bool {
        self.shared
    }
}

/// The graph file of `root`: [`StorePlace::graph`] of its place.
pub fn graph_of(root: &Path) -> PathBuf {
    StorePlace::of(root).graph()
}

/// The directory of `root`'s graph: [`StorePlace::dir`] of its place.
pub fn store_dir(root: &Path) -> PathBuf {
    StorePlace::of(root).dir
}

/// Whether `root` has a code graph at its place: the live one, or an older
/// one the migration has yet to rename ([`crate::graph::names::store_present`]).
/// In a shared place the graph is the repository's, so there `root` also has
/// to be in use: it has an `.infigraph` of its own, which the first command
/// that indexes it makes. That still does not say `root` has a view in the
/// graph: a worktree with only a config file reads as having no index when it
/// is opened.
pub fn code_store_present(root: &Path) -> bool {
    let place = StorePlace::of(root);
    crate::graph::names::store_present(place.dir())
        && (!place.is_shared() || root.join(".infigraph").exists())
}

/// The project whose config speaks for a store in `store_dir`: the checkout
/// for a private store, the main worktree for a shared one. `None` for a
/// directory that is neither (a bare repository's store, a test's tempdir).
pub fn config_root_of_store(store_dir: &Path) -> Option<&Path> {
    let parent = store_dir.parent()?;
    let name = store_dir.file_name()?;
    if name == ".infigraph" {
        return Some(parent);
    }
    if name == SHARED_DIR && parent.file_name() == Some(std::ffi::OsStr::new(".git")) {
        return parent.parent();
    }
    None
}

/// Whether this process may find a root's graph at a shared place: one that
/// opens graphs itself, and one that routes through a daemon, whose daemon
/// hosts every worktree of the repository on the one graph
/// ([`this_process_hosts_roots`]). Not a process that serves one root to
/// others (an in-process watcher), and not a backend with no file of its own.
fn opens_graphs_itself() -> bool {
    matches!(
        crate::selected_backend(),
        crate::BackendChoice::Kuzu | crate::BackendChoice::Daemon
    ) && !serves_one_root()
}

static SERVES_ONE_ROOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Marks this process as one that serves a root to others (a daemon, an
/// in-process watcher): from here on every place it asks for is private.
/// Called before the process opens anything.
pub fn this_process_serves_one_root() {
    SERVES_ONE_ROOT.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn serves_one_root() -> bool {
    SERVES_ONE_ROOT.load(std::sync::atomic::Ordering::SeqCst)
}

static HOSTS_ROOTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Marks this process as one that may run a write coordinator for each of
/// several worktrees on the one graph they share. A coordinator refuses a
/// shared place in any other process: there it would be a second writer of
/// other worktrees' graph, with nothing between them.
pub fn this_process_hosts_roots() {
    HOSTS_ROOTS.store(true, std::sync::atomic::Ordering::SeqCst);
}

static HOSTED_PLACE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// [`this_process_hosts_roots`] for the daemon that hosts the graph in
/// `store_dir`: from here on the worktrees of that repository are in that
/// place for this process, whatever `[graph] shared_worktrees` comes to say.
/// The setting is read when a daemon starts; a running one keeps its answer.
pub fn this_process_hosts(store_dir: &Path) {
    *HOSTED_PLACE.lock().unwrap_or_else(|e| e.into_inner()) = Some(store_dir.to_path_buf());
    this_process_hosts_roots();
}

fn hosted_place() -> Option<PathBuf> {
    HOSTED_PLACE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Whether [`this_process_hosts_roots`] was said.
pub fn process_hosts_roots() -> bool {
    HOSTS_ROOTS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Where the worktrees of `root`'s repository keep one graph when they share,
/// whatever `[graph] shared_worktrees` says now. `None` for a root that is not
/// the root of a git worktree. For finding a daemon that hosts the place: it
/// keeps the place it started with, and the setting may have changed since.
pub fn shared_place_of(root: &Path) -> Option<PathBuf> {
    GitLayout::of(&canonicalize_lenient(root)).map(|layout| layout.common_dir.join(SHARED_DIR))
}

/// Whether `root` is a worktree of a repository whose worktrees are set to
/// share one graph, whatever this process is and whichever backend it reads
/// with. For a reader behind a daemon, which has to know that the graph it is
/// answered from may hold other worktrees' rows even where its own place
/// could not be asked.
pub fn sharing_may_apply(root: &Path) -> bool {
    GitLayout::of(&canonicalize_lenient(root)).is_some_and(|layout| sharing_is_on(&layout))
}

fn sharing_is_on(layout: &GitLayout) -> bool {
    let scope = match &layout.main_root {
        Some(main) => ConfigScope::Project(main),
        None => ConfigScope::User,
    };
    crate::graph::Graph::resolve_or_default(crate::graph::RawGraph::default(), scope)
        .shared_worktrees
        .0
}

/// What `.git` at a worktree's root says about its repository.
struct GitLayout {
    /// The repository's own directory: `.git` of the main worktree, or a
    /// bare repository.
    common_dir: PathBuf,
    /// The main worktree; `None` for a bare repository.
    main_root: Option<PathBuf>,
}

impl GitLayout {
    /// `None` unless `root` is the root of a worktree: a directory inside
    /// one, a submodule and a directory outside git all share nothing.
    fn of(root: &Path) -> Option<GitLayout> {
        let dot_git = root.join(".git");
        if dot_git.is_dir() {
            return Some(GitLayout {
                common_dir: canonicalize_lenient(&dot_git),
                main_root: Some(root.to_path_buf()),
            });
        }
        // A linked worktree: `.git` is a file naming its own directory under
        // the repository's `worktrees/`, which names the common dir.
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir = Path::new(text.strip_prefix("gitdir:")?.trim());
        if !gitdir.components().any(|c| c.as_os_str() == "worktrees") {
            return None;
        }
        let gitdir = if gitdir.is_absolute() {
            gitdir.to_path_buf()
        } else {
            root.join(gitdir)
        };
        // Git lists a worktree by an entry that points back at the worktree's
        // `.git` file. A directory holding a copy of that file is not one.
        let back = std::fs::read_to_string(gitdir.join("gitdir")).ok()?;
        if canonicalize_lenient(Path::new(back.trim())) != canonicalize_lenient(&dot_git) {
            return None;
        }
        let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        let common = Path::new(common.trim());
        let common_dir = if common.is_absolute() {
            common.to_path_buf()
        } else {
            gitdir.join(common)
        }
        .canonicalize()
        .ok()?;
        let main_root = (common_dir.file_name() == Some(std::ffi::OsStr::new(".git")))
            .then(|| common_dir.parent().map(Path::to_path_buf))
            .flatten();
        Some(GitLayout {
            common_dir,
            main_root,
        })
    }
}
