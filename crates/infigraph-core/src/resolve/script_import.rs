//! What a TypeScript or JavaScript call reaches through the file's own
//! relative imports. Only an exact match counts: the call's name (or its
//! `ns.` prefix) is one the file imports, and the file that import names
//! defines it. Anything else is left to the name-based strategies.

use std::collections::HashMap;

use crate::model::{Relation, RelationKind};

/// Each name a file imports relatively, a namespace as `*ns`, with the
/// imported file's path without its extension.
pub(super) struct ScriptImports<'r> {
    bound: HashMap<&'r str, String>,
}

impl<'r> ScriptImports<'r> {
    pub(super) fn of(file: &str, relations: &'r [Relation]) -> Self {
        let mut bound = HashMap::new();
        for import in relations.iter().filter(|r| r.kind == RelationKind::Imports) {
            let module = import
                .target_id
                .strip_prefix(file)
                .and_then(|rest| rest.strip_prefix("::"));
            let (Some(names), Some(module)) = (import.receiver.as_deref(), module) else {
                continue;
            };
            let Some(path) = relative_to(file, module.trim_matches(['\'', '"', '`'])) else {
                continue;
            };
            for name in names.split(',') {
                bound.insert(name, path.clone());
            }
        }
        Self { bound }
    }

    /// The one function `receiver.name()` or `name()` reaches by an import.
    pub(super) fn target<'s>(
        &self,
        receiver: Option<&str>,
        name: &str,
        symbols: &'s HashMap<String, Vec<(String, String, String)>>,
    ) -> Option<&'s str> {
        let module = match receiver {
            None => self.bound.get(name)?,
            Some(namespace) => self.bound.get(format!("*{namespace}").as_str())?,
        };
        let mut found = symbols.get(name)?.iter().filter(|(id, file, kind)| {
            (kind == "Function" || kind == "Method")
                && without_script_extension(file)
                    .is_some_and(|f| f == module || f.strip_suffix("/index") == Some(module))
                && super::rust_path::is_free(id, file, name)
        });
        match (found.next(), found.next()) {
            (Some((id, _, _)), None) => Some(id),
            _ => None,
        }
    }
}

fn without_script_extension(path: &str) -> Option<&str> {
    const SCRIPT: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
    let (stem, extension) = path.rsplit_once('.')?;
    SCRIPT.contains(&extension).then_some(stem)
}

/// The project path `specifier` names from `file`, without its extension;
/// `None` for a package, or a path that climbs out of the project.
fn relative_to(file: &str, specifier: &str) -> Option<String> {
    if !specifier.starts_with('.') {
        return None;
    }
    let mut parts: Vec<&str> = file.split('/').collect();
    parts.pop();
    for part in specifier.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let path = parts.join("/");
    Some(without_script_extension(&path).unwrap_or(&path).to_string())
}
