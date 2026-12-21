use super::SymbolDiff;
use crate::graph::symbol_text;

pub fn format_diff(diff: &SymbolDiff) -> String {
    if diff.changes.is_empty() {
        return format!(
            "No symbol-level changes between '{}' and '{}'.",
            diff.old_ref, diff.new_ref
        );
    }

    let added = diff.added().count();
    let removed = diff.removed().count();
    let modified = diff.modified().count();

    let mut out = format!(
        "Semantic diff {} → {}  [+{} added  -{} removed  ~{} modified]\n\n",
        diff.old_ref, diff.new_ref, added, removed, modified
    );

    let mut cur_file = String::new();
    for c in &diff.changes {
        if c.file != cur_file {
            out.push_str(&format!("  {}\n", c.file));
            cur_file = c.file.clone();
        }
        let callers = if c.caller_count > 0 {
            format!("  [{} callers]", c.caller_count)
        } else {
            String::new()
        };
        // A diff recorded before ids were kept has only the name.
        let id = if c.id.is_empty() { &c.name } else { &c.id };
        out.push_str(&format!(
            "    {}  {}{}\n",
            c.change,
            symbol_text::symbol_line(&c.kind, id, 0, 0),
            callers
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::format_diff;
    use crate::diff::{ChangeKind, SymbolChange, SymbolDiff};

    fn change(id: &str, kind: &str, change: ChangeKind, caller_count: usize) -> SymbolChange {
        SymbolChange {
            id: id.into(),
            name: id.rsplit("::").next().unwrap().into(),
            kind: kind.into(),
            file: id.split("::").next().unwrap().into(),
            change,
            caller_count,
        }
    }

    /// Two methods of one name in one file are told apart by their ids.
    #[test]
    fn a_change_names_its_symbol_by_id_under_the_file_heading() {
        let diff = SymbolDiff {
            old_ref: "main".into(),
            new_ref: "HEAD".into(),
            changes: vec![
                change("src/a.rs::Walk::new", "Method", ChangeKind::Removed, 0),
                change(
                    "src/a.rs::Impact::new",
                    "Method",
                    ChangeKind::BodyChanged,
                    2,
                ),
                change("src/b.rs::run", "Function", ChangeKind::Added, 0),
            ],
        };
        assert_eq!(
            format_diff(&diff),
            "Semantic diff main → HEAD  [+1 added  -1 removed  ~1 modified]\n\n  \
             src/a.rs\n    \
             REMOVED  Method src/a.rs::Walk::new\n    \
             BODY_CHANGED  Method src/a.rs::Impact::new  [2 callers]\n  \
             src/b.rs\n    \
             ADDED  Function src/b.rs::run\n"
        );
    }
}
