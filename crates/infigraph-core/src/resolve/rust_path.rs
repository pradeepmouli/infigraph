//! What a Rust call written through a path (`crate::slot::f()`,
//! `Widget::new()`) reaches. The path is evidence, so nothing here falls back
//! to the bare name: `std::fs::write()` and `Vec::new()` must link to nothing
//! rather than to whatever the project calls `write` or `new`. A re-export or
//! a renamed import is left unlinked; SCIP covers those.

use std::collections::HashMap;

/// The call to resolve, and where it was written.
pub(super) struct PathCall<'a> {
    /// The path before the name, without generics: `crate::slot`.
    pub path: &'a str,
    pub name: &'a str,
    pub file: &'a str,
    /// The type whose method made the call, for `Self::f()`.
    pub caller_type: Option<&'a str>,
    /// The paths the calling file imports, as written.
    pub imports: &'a [&'a str],
}

/// The id of the one symbol `call` names, `None` when none or several do.
/// `symbols` maps a bare name to `(id, file, kind)`, and `members` maps
/// `Type::name` to `(id, file)`.
pub(super) fn resolve<'s>(
    call: &PathCall,
    symbols: &'s HashMap<String, Vec<(String, String, String)>>,
    members: &HashMap<&'s str, Vec<(&'s str, &'s str)>>,
) -> Option<&'s str> {
    let segments: Vec<&str> = call.path.split("::").filter(|s| !s.is_empty()).collect();
    let (first, last) = (*segments.first()?, *segments.last()?);
    if is_standard_library(first) {
        return None;
    }
    let caller = Module::of(call.file);
    let in_project_path = matches!(first, "crate" | "self" | "super");
    // The modules the path names, past `crate::`, `self::` and `super::`.
    let named: Vec<&str> = segments
        .iter()
        .copied()
        .skip_while(|s| matches!(*s, "crate" | "self" | "super"))
        .collect();

    if last == "Self" || last.starts_with(char::is_uppercase) {
        let type_name = if last == "Self" {
            call.caller_type?
        } else {
            last
        };
        // Where the type comes from, when the path or a `use` says: the
        // project's `Command` is not `std::process::Command`, nor its `Mutex`
        // tokio's. `Self` needs no telling, it is the type at hand.
        let origin = match named.split_last() {
            _ if last == "Self" => None,
            Some((_, [first_module, ..])) => (!in_project_path).then_some(*first_module),
            _ => call
                .imports
                .iter()
                .find(|path| path.rsplit("::").next() == Some(type_name))
                .and_then(|path| path.split("::").next())
                .filter(|s| !matches!(*s, "crate" | "self" | "super")),
        };
        if origin.is_some_and(is_standard_library) {
            return None;
        }
        let candidates: Vec<Candidate> = members
            .get(format!("{type_name}::{}", call.name).as_str())?
            .iter()
            .copied()
            .filter(|(_, file)| file.ends_with(".rs"))
            .filter(|(_, file)| origin.is_none_or(|o| Module::of(file).path.iter().any(|m| m == o)))
            .collect();
        // A type is often re-exported above the file that defines it, so the
        // modules before it only rank the candidates.
        let modules = named.split_last().map_or(&[][..], |(_, before)| before);
        return only(narrow(
            candidates,
            &[
                &|(_, file)| *file == call.file,
                &|(_, file)| Module::of(file).ends_with(modules),
                &|(_, file)| Module::of(file).root == caller.root,
            ],
        ))
        .map(|(id, _)| id);
    }

    let free: Vec<Candidate> = symbols
        .get(call.name)?
        .iter()
        .filter(|(id, file, kind)| {
            kind == "Function" && file.ends_with(".rs") && is_free(id, file, call.name)
        })
        .map(|(id, file, _)| (id.as_str(), file.as_str()))
        .collect();
    let in_caller_file = free.iter().find(|(_, file)| *file == call.file);

    if named.is_empty() {
        // `self::f` is in this module. So is `super::f` from an inline
        // `mod tests`, which has no file of its own to step out of.
        if let Some((id, _)) = in_caller_file {
            return Some(id);
        }
        let supers = segments.iter().filter(|s| **s == "super").count();
        let in_crate = free
            .into_iter()
            .filter(|(_, file)| Module::of(file).root == caller.root);
        let found: Vec<_> = if supers > 0 {
            let above = &caller.path[..caller.path.len().checked_sub(supers)?];
            in_crate
                .filter(|(_, file)| Module::of(file).path == above)
                .collect()
        } else {
            in_crate.collect()
        };
        return only(found).map(|(id, _)| id);
    }

    let candidates: Vec<Candidate> = free
        .into_iter()
        .filter(|(_, file)| {
            let module = Module::of(file);
            module.ends_with(&named) && (!in_project_path || module.root == caller.root)
        })
        .collect();
    only(narrow(
        candidates,
        &[&|(_, file)| Module::of(file).root == caller.root],
    ))
    .map(|(id, _)| id)
}

fn is_standard_library(segment: &str) -> bool {
    matches!(segment, "std" | "core" | "alloc")
}

/// Whether `id` is a function of the file itself, not of a type within it.
pub(super) fn is_free(id: &str, file: &str, name: &str) -> bool {
    id.strip_prefix(file)
        .and_then(|rest| rest.strip_prefix("::"))
        .is_some_and(|rest| rest.split('#').next() == Some(name))
}

/// A symbol's id and its file.
type Candidate<'c> = (&'c str, &'c str);

/// Keeps what each preference in turn favours, unless it favours nothing.
fn narrow<'c>(
    mut candidates: Vec<Candidate<'c>>,
    preferences: &[&dyn Fn(&Candidate) -> bool],
) -> Vec<Candidate<'c>> {
    for prefers in preferences {
        if candidates.iter().any(prefers) {
            candidates.retain(|c| prefers(c));
        }
    }
    candidates
}

fn only<T: Copy>(found: Vec<T>) -> Option<T> {
    match found[..] {
        [one] => Some(one),
        _ => None,
    }
}

/// Where a file sits in its crate, read from its path alone.
struct Module {
    /// The directory of the crate, empty when the path has no `src`.
    root: String,
    /// The crate's name, then each module down to the file's own.
    path: Vec<String>,
}

impl Module {
    fn of(file: &str) -> Self {
        let mut parts: Vec<&str> = file.split('/').collect();
        if let Some(leaf) = parts.pop() {
            let stem = leaf.strip_suffix(".rs").unwrap_or(leaf);
            if !matches!(stem, "mod" | "lib" | "main") {
                parts.push(stem);
            }
        }
        match parts.iter().rposition(|p| *p == "src") {
            Some(src) => {
                let name = src.checked_sub(1).map_or("", |i| parts[i]);
                let path = std::iter::once(name.replace('-', "_"))
                    .chain(parts[src + 1..].iter().map(|p| p.to_string()))
                    .collect();
                Module {
                    root: parts[..src].join("/"),
                    path,
                }
            }
            None => Module {
                root: String::new(),
                path: parts.iter().map(|p| p.replace('-', "_")).collect(),
            },
        }
    }

    fn ends_with(&self, segments: &[&str]) -> bool {
        self.path.len() >= segments.len()
            && self.path[self.path.len() - segments.len()..]
                .iter()
                .zip(segments)
                .all(|(a, b)| a == b)
    }
}
