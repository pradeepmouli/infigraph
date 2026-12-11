//! Resolving a user-supplied path to the project root that owns it.
//!
//! Every entry point must agree on this. When they disagree the damage is
//! silent and permanent: running a command from a subdirectory creates a
//! second `.infigraph/` there, and because a store with a `graph` in it
//! *is* a project, every later lookup — including ones that would have
//! walked up correctly — stops at the new one instead of the real root.
//! One stray invocation forks a repo into two indexes, two daemons and two
//! sockets, and nothing ever merges them back.

use std::path::{Path, PathBuf};

/// Whether `path` is known not to exist: the one test before anything acts on
/// a project being gone (evicting its registry entry, a daemon leaving its
/// root). A path that cannot be examined (no permission, an I/O error) is not
/// known to be gone, unlike with `Path::exists`, which reads every error as
/// "no".
pub fn known_missing(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// A `.infigraph/` that belongs to a project rather than to the user.
///
/// The user-level `~/.infigraph/` also holds a `graph`, so a graph alone
/// does not make a project: see [`is_global_store_root`]. Without that check
/// a repo living under `$HOME` resolves to the global store.
pub fn is_project_store(dir: &Path) -> bool {
    crate::graph::names::store_present(&dir.join(".infigraph")) && !is_global_store_root(dir)
}

/// Whether `dir`'s `.infigraph/` is the user's global store: `dir` is the
/// account's home (asked of the OS, not `HOME`), or it already holds the
/// `registry.json` only the global store has -- which is also how a test
/// that points `HOME` at a temp dir gets the same answer.
///
/// Such a directory is never a project, whatever markers it carries.
pub fn is_global_store_root(dir: &Path) -> bool {
    dir.join(".infigraph").join("registry.json").exists() || crate::instances::is_account_home(dir)
}

/// The repo root for `start`, identified by a `.git` entry.
///
/// Matches a file as well as a directory: a linked worktree's `.git` is a
/// file pointing at the real git dir.
pub fn git_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// `path` canonicalised even when it no longer exists: the deepest existing
/// ancestor is canonicalised and the missing components are joined back on.
///
/// A removed worktree is the case this exists for. Plain `canonicalize`
/// fails on it, and falling back to the raw path gives a different answer
/// than the path got while it existed whenever an ancestor is a symlink
/// (macOS's `/var` -> `/private/var`) or the path is relative -- so a daemon
/// endpoint or registry entry keyed on the canonical form is missed. Falls
/// back to `path` unchanged only when not even an ancestor resolves.
pub fn canonicalize_lenient(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let Ok(absolute) = std::path::absolute(path) else {
        return path.to_path_buf();
    };
    let mut missing = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(base) = current.canonicalize() {
            return missing.iter().rev().fold(base, |acc, name| acc.join(name));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `dir` is the root of a linked git worktree: its `.git` is a file
/// pointing into the main repository's `worktrees/` directory (a submodule's
/// points elsewhere, a clone's or the main checkout's is a directory).
pub fn is_linked_worktree_root(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".git")).is_ok_and(|text| {
        text.strip_prefix("gitdir:").is_some_and(|gitdir| {
            Path::new(gitdir.trim())
                .components()
                .any(|c| c.as_os_str() == "worktrees")
        })
    })
}

/// Resolve `start` to the project root that should own it.
///
/// In order: `start` itself if it is already a project store; else the
/// nearest ancestor that is, never passing the root of a linked worktree
/// (which is its own project, indexed or not: resolving past it answered from
/// the checkout that holds it, silently); else the git root, so that a *first* index run
/// from a subdirectory still lands at the repo root rather than creating a
/// store wherever the command happened to be typed; else `start` unchanged.
///
/// The git-root step is what makes resolution per-repo instead of per-path.
/// The ancestor walk alone only helps once a repo has been indexed at its
/// root — it cannot fix the very invocation that puts the store in the
/// wrong place to begin with.
pub fn resolve_project_root(start: &Path) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());

    if is_project_store(&start) {
        return start;
    }

    let mut current = start.as_path();
    loop {
        if is_linked_worktree_root(current) {
            return current.to_path_buf();
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if is_project_store(parent) {
            return parent.to_path_buf();
        }
        current = parent;
    }

    if let Some(root) = git_root(&start) {
        return root;
    }

    start
}

/// A path's identity: `(device, inode)` plus its birth time where the
/// platform and filesystem report one. `None` if nothing is there or the
/// platform has no such notion. Used for the watched root directory and for
/// the read service's socket file (#187). Cheap (one `stat`/`statx`), so it can ride
/// the coordinator's `COORDINATOR_TICK` cadence.
///
/// `(dev, ino)` alone is not enough. Linux recycles inode numbers eagerly --
/// deleting a directory and creating another at the same path routinely lands
/// on the same inode -- so the pair compares equal and a replaced root reads
/// as unchanged, which is precisely the #136 case this exists to catch. macOS
/// does not recycle as readily, which is why the gap survived until this tree
/// was first built and tested on Linux.
///
/// Birth time is an *additional* discriminator, never a replacement:
/// `Metadata::created()` is `statx(STATX_BTIME)` on Linux and is `Err` on
/// filesystems that record no birth time, in which case the identity degrades
/// to the previous `(dev, ino)` behaviour rather than failing open or closed.
///
/// Status-change time (`ctime`) is deliberately NOT used, despite also moving
/// on recreation: it moves whenever a subdirectory is created inside the root
/// too -- which the resurrection path itself does -- so it would report a
/// live root as gone. A false "the root vanished" shutdown is worse than the
/// missed detection this is fixing.
pub(crate) type PathIdentity = (u64, u64, Option<std::time::SystemTime>);

pub(crate) fn path_identity(dir: &Path) -> Option<PathIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir)
            .ok()
            .map(|m| (m.dev(), m.ino(), m.created().ok()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{canonicalize_lenient, resolve_project_root};

    #[test]
    fn a_deleted_path_canonicalises_to_what_it_was_while_it_existed() {
        let parent = tempfile::tempdir().unwrap();
        let gone = parent.path().join("wt").join("nested");
        std::fs::create_dir_all(&gone).unwrap();
        let while_alive = canon(&gone);
        std::fs::remove_dir_all(parent.path().join("wt")).unwrap();
        // `parent.path()` is the raw, possibly symlinked (macOS `/var`) form.
        assert_eq!(canonicalize_lenient(&gone), while_alive);
    }

    #[test]
    fn a_path_with_no_resolvable_ancestor_is_returned_unchanged() {
        let p = std::path::Path::new("");
        assert_eq!(canonicalize_lenient(p), p);
    }

    /// Compare against the canonical form: `resolve_project_root`
    /// canonicalises, and on macOS a tempdir's `/var/...` is a symlink to
    /// `/private/var/...`, so the raw path never matches.
    fn canon(p: &std::path::Path) -> std::path::PathBuf {
        p.canonicalize().unwrap()
    }

    fn make_store(dir: &std::path::Path) {
        let ig = dir.join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        std::fs::write(ig.join(crate::graph::names::STEM), b"x").unwrap();
    }

    #[test]
    fn a_path_inside_an_indexed_project_resolves_to_that_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        make_store(root);
        let deep = root.join("packages/codegen/src/emitters");
        std::fs::create_dir_all(&deep).unwrap();

        assert_eq!(
            resolve_project_root(&deep),
            canon(root),
            "a subdirectory of an indexed project must resolve to the project \
             root; resolving to itself is what forks a second store"
        );
    }

    #[test]
    fn a_project_root_resolves_to_itself() {
        let tmp = tempfile::tempdir().unwrap();
        make_store(tmp.path());
        assert_eq!(resolve_project_root(tmp.path()), canon(tmp.path()));
    }

    #[test]
    fn a_user_level_store_is_not_mistaken_for_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let ig = home.join(".infigraph");
        std::fs::create_dir_all(&ig).unwrap();
        std::fs::write(ig.join(crate::graph::names::STEM), b"x").unwrap();
        std::fs::write(ig.join("registry.json"), b"{}").unwrap();
        let repo = home.join("code/myrepo");
        std::fs::create_dir_all(&repo).unwrap();

        assert_ne!(
            resolve_project_root(&repo),
            canon(home),
            "the global ~/.infigraph has a graph too; only registry.json \
             distinguishes it, and resolving a repo onto it is catastrophic"
        );
    }

    #[test]
    fn an_unindexed_subdirectory_resolves_to_its_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let deep = root.join("packages/tools/src");
        std::fs::create_dir_all(&deep).unwrap();

        assert_eq!(
            resolve_project_root(&deep),
            canon(root),
            "a first index run from a subdirectory must still land at the \
             repo root, or it creates the store in the wrong place"
        );
    }
}
