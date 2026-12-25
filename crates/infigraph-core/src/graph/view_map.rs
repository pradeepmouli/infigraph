//! From an id to the key of the row that holds it.
//!
//! Rows that belong to a file are keyed by the file's content, so that two versions of one
//! file can sit in one store: the primary key is `vkey`, today's id and a short form of
//! the file's content hash, and `id` is an ordinary column that keeps its text. Rows no
//! file version owns (a cluster, a dependency, a symbol outside the tree) are keyed by the
//! view that computed them.
//!
//! A lookup by id would read the whole table, since `id` is no longer the key
//! (`tests/engine_key_assumptions.rs`). So a statement names the key instead, and it does
//! so without knowing it: the text carries a marker, [`marker`], and the store replaces
//! each marker with the key just before the statement reaches the engine ([`resolve`]),
//! from the view's [`ViewMap`]. A client behind the daemon builds the same text and needs
//! no map of its own. A marker that reaches the engine unresolved is an unknown function,
//! which fails by name.

use std::collections::HashMap;

use anyhow::{anyhow, Result};

/// How much of a content hash a key carries, unless two contents of one path share it.
pub const SHORT_HASH_LEN: usize = 16;

/// The name of the marker: `KEY_OF(view, 'id')`.
pub const MARKER: &str = "KEY_OF";

/// The path an id belongs to: the text before the first `::`, or all of it for the id of a
/// file or a module.
pub fn path_of(id: &str) -> &str {
    id.split_once("::").map_or(id, |(path, _)| path)
}

/// The short form of a content hash that a key carries.
pub fn short_hash(content_hash: &str) -> &str {
    content_hash.get(..SHORT_HASH_LEN).unwrap_or(content_hash)
}

/// The key of a row that belongs to a file version whose hash, in the form in use, is `h`.
pub fn versioned_key(id: &str, h: &str) -> String {
    format!("{id}@{h}")
}

/// The key of a row that no file version owns, in view number `view`.
pub fn view_key(view: u8, id: &str) -> String {
    format!("v{view}:{id}")
}

/// The form of the hash that a file's keys were written with: what follows `{id}@` in its
/// `Module` row's key. `None` for a row keyed by its view (a path may itself hold an `@`,
/// so the id is taken off the front, never searched for from the back).
pub fn hash_in_key<'a>(id: &str, vkey: &'a str) -> Option<&'a str> {
    vkey.strip_prefix(id)?.strip_prefix('@')
}

/// One view's files: each path, and the form of its content hash that its rows' keys
/// carry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ViewMap {
    hash_of: HashMap<String, String>,
}

impl ViewMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// From the view's `Module` rows, as `(id, vkey)`: a module's id is its file's path.
    pub fn from_rows(rows: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut map = Self::new();
        for (path, vkey) in rows {
            if let Some(h) = hash_in_key(&path, &vkey) {
                map.set(&path, h);
            }
        }
        map
    }

    /// The view now holds `path` at the version whose keys carry `h`.
    pub fn set(&mut self, path: &str, h: &str) {
        self.hash_of.insert(path.to_string(), h.to_string());
    }

    /// The view no longer holds `path`.
    pub fn remove(&mut self, path: &str) {
        self.hash_of.remove(path);
    }

    /// The form of `path`'s hash that its keys carry, when the view holds the path.
    pub fn hash_of(&self, path: &str) -> Option<&str> {
        self.hash_of.get(path).map(String::as_str)
    }

    /// The key of the row with this id in view number `view`. A row of a file the view
    /// holds is keyed by that file's version; any other row by the view. So an id the view
    /// does not hold gets a key no row has, and a statement that looks for it finds
    /// nothing.
    pub fn key_of(&self, view: u8, id: &str) -> String {
        match self.hash_of(path_of(id)) {
            Some(h) => versioned_key(id, h),
            None => view_key(view, id),
        }
    }

    pub fn len(&self) -> usize {
        self.hash_of.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hash_of.is_empty()
    }
}

/// How an id is written inside a single-quoted literal. The same folding and escaping as
/// every other id in a statement (`store_util::escape`), so the key a marker resolves to
/// is the key the writer stored.
fn escape(s: &str) -> String {
    super::store_util::escape(s)
}

/// Undo the two escapes [`escape`] adds. What it folded (a newline, a tab) stays folded,
/// as it is in the stored id.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            other => out.push(other),
        }
    }
    out
}

/// The text that stands for the key of `id` in view number `view`.
pub fn marker(view: u8, id: &str) -> String {
    format!("{MARKER}({view}, '{}')", escape(id))
}

/// Whether `text` may hold a marker. Cheap, and true for a marker inside a string literal
/// too: [`resolve`] decides.
pub fn has_marker(text: &str) -> bool {
    text.contains("KEY_OF(")
}

/// `text` with every marker replaced by the quoted key that `key_of(view, id)` answers.
/// Text inside a string literal or a quoted name is left as it is: a caller's query that
/// searches for the marker's own spelling is not rewritten.
pub fn resolve(text: &str, key_of: impl Fn(u8, &str) -> String) -> Result<String> {
    if !has_marker(text) {
        return Ok(text.to_string());
    }
    let open = "KEY_OF(";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut quote: Option<char> = None;
    let mut last = ' ';
    while let Some(c) = rest.chars().next() {
        if let Some(q) = quote {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            if c == '\\' {
                if let Some(escaped) = rest.chars().next() {
                    out.push(escaped);
                    rest = &rest[escaped.len_utf8()..];
                }
            } else if c == q {
                quote = None;
            }
            last = c;
            continue;
        }
        let starts_a_name = last.is_alphanumeric() || last == '_';
        if rest.starts_with(open) && !starts_a_name {
            let (view, id, consumed) = parse_marker(rest)
                .ok_or_else(|| anyhow!("a malformed {MARKER} marker in a statement: {rest:.80}"))?;
            out.push('\'');
            out.push_str(&escape(&key_of(view, &id)));
            out.push('\'');
            rest = &rest[consumed..];
            last = '\'';
            continue;
        }
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
        last = c;
    }
    Ok(out)
}

/// The numbers of the views that the markers of `text` name.
pub fn views_named(text: &str) -> Result<std::collections::BTreeSet<u8>> {
    let views = std::cell::RefCell::new(std::collections::BTreeSet::new());
    resolve(text, |view, _| {
        views.borrow_mut().insert(view);
        String::new()
    })?;
    Ok(views.into_inner())
}

/// The view number, the id and the length of the marker that `text` starts with.
fn parse_marker(text: &str) -> Option<(u8, String, usize)> {
    let body = text.strip_prefix("KEY_OF(")?;
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    let view: u8 = body.get(..digits)?.parse().ok()?;
    let after_view = body.get(digits..)?.trim_start();
    let after_comma = after_view.strip_prefix(',')?.trim_start();
    let literal = after_comma.strip_prefix('\'')?;
    let mut end = None;
    let mut chars = literal.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' => {
                end = Some(at);
                break;
            }
            _ => {}
        }
    }
    let end = end?;
    let id = unescape(&literal[..end]);
    let after_literal = literal[end + 1..].trim_start();
    let tail = after_literal.strip_prefix(')')?;
    Some((view, id, text.len() - tail.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn map() -> ViewMap {
        let mut map = ViewMap::new();
        map.set("app/a.py", short_hash(HASH));
        map
    }

    #[test]
    fn a_file_rows_key_is_its_id_and_sixteen_characters_of_the_hash() {
        let map = map();
        assert_eq!(short_hash(HASH), "0123456789abcdef");
        assert_eq!(map.key_of(0, "app/a.py::f"), "app/a.py::f@0123456789abcdef");
        assert_eq!(map.key_of(0, "app/a.py"), "app/a.py@0123456789abcdef");
        assert_eq!(
            map.key_of(3, "app/a.py::Class::method"),
            "app/a.py::Class::method@0123456789abcdef"
        );
    }

    #[test]
    fn an_id_whose_path_the_map_lacks_gets_the_view_key() {
        let map = map();
        assert_eq!(map.key_of(0, "app/b.py::f"), "v0:app/b.py::f");
        assert_eq!(map.key_of(5, "cluster_7"), "v5:cluster_7");
        assert_eq!(
            map.key_of(0, "external::svc::GET /y"),
            "v0:external::svc::GET /y"
        );
        let mut map = map;
        map.remove("app/a.py");
        assert_eq!(map.key_of(0, "app/a.py::f"), "v0:app/a.py::f");
        assert!(map.is_empty());
    }

    #[test]
    fn a_map_is_rebuilt_from_the_keys_of_the_views_module_rows() {
        let other = "0123456789abcdefffffffffffffffffffffffffffffffffffffffffffffffff";
        let map = ViewMap::from_rows([
            (
                "app/a.py".to_string(),
                "app/a.py@0123456789abcdef".to_string(),
            ),
            // A path whose rows carry the whole hash, after a clash on the short form.
            ("app/b.py".to_string(), format!("app/b.py@{other}")),
            // An `@` in a path is part of the path: the hash follows the last one.
            (
                "pkg@2/c.py".to_string(),
                "pkg@2/c.py@0000000000000000".to_string(),
            ),
        ]);
        assert_eq!(map.len(), 3);
        assert_eq!(map.hash_of("app/a.py"), Some("0123456789abcdef"));
        assert_eq!(map.hash_of("app/b.py"), Some(other));
        assert_eq!(
            map.key_of(0, "pkg@2/c.py::f"),
            "pkg@2/c.py::f@0000000000000000"
        );
    }

    #[test]
    fn a_marker_round_trips_an_id_with_quotes_and_backslashes() {
        let ids = [
            "app/a.py::f",
            "app/it's.py::say(\"hi\")",
            r"win\path.py::f",
            "app/a.py::operator)",
            "app/ünï.py::f",
        ];
        for id in ids {
            let text = format!(
                "MATCH (s:Symbol) WHERE s.vkey = {} RETURN s.id",
                marker(2, id)
            );
            let resolved = resolve(&text, |view, got| {
                assert_eq!((view, got), (2, id));
                format!("{got}@h")
            })
            .unwrap();
            assert_eq!(
                resolved,
                format!(
                    "MATCH (s:Symbol) WHERE s.vkey = '{}' RETURN s.id",
                    escape(&format!("{id}@h"))
                )
            );
        }
    }

    #[test]
    fn every_marker_in_a_statement_is_resolved() {
        let text = format!(
            "UNWIND [{{a: {}, b: {}}}] AS p MATCH (a:Symbol) WHERE a.vkey = p.a RETURN a.id",
            marker(0, "x.py::f"),
            marker(0, "y.py::g")
        );
        let resolved = resolve(&text, |_, id| format!("K[{id}]")).unwrap();
        assert_eq!(
            resolved,
            "UNWIND [{a: 'K[x.py::f]', b: 'K[y.py::g]'}] AS p MATCH (a:Symbol) \
             WHERE a.vkey = p.a RETURN a.id"
        );
    }

    #[test]
    fn a_marker_inside_a_string_literal_is_left_alone() {
        for text in [
            "MATCH (s:Symbol) WHERE s.docstring CONTAINS 'KEY_OF(0, \\'x\\')' RETURN s.id",
            "MATCH (s:Symbol) WHERE s.name = \"KEY_OF(0, 'x')\" RETURN s.id",
            "MATCH (s:Symbol) RETURN s.id AS `KEY_OF(0, 'x')`",
            "MATCH (s:Symbol) WHERE s.name = 'MY_KEY_OF(' RETURN s.id",
        ] {
            let resolved = resolve(text, |_, _| panic!("nothing to resolve in {text}")).unwrap();
            assert_eq!(resolved, text);
        }
        // A name that only ends like the marker is not one.
        let text = "RETURN MONKEY_OF(1)";
        assert_eq!(resolve(text, |_, _| unreachable!()).unwrap(), text);
    }

    #[test]
    fn a_malformed_marker_is_an_error() {
        for text in [
            "MATCH (s:Symbol) WHERE s.vkey = KEY_OF(0, 'x RETURN s.id",
            "MATCH (s:Symbol) WHERE s.vkey = KEY_OF('x') RETURN s.id",
            "MATCH (s:Symbol) WHERE s.vkey = KEY_OF(0, x) RETURN s.id",
            "MATCH (s:Symbol) WHERE s.vkey = KEY_OF(999, 'x') RETURN s.id",
        ] {
            let err = resolve(text, |_, id| id.to_string()).unwrap_err();
            assert!(err.to_string().contains("malformed"), "{text}: {err}");
        }
    }

    #[test]
    fn the_views_a_statement_names_are_those_of_its_markers() {
        let text = format!(
            "MATCH (a:Symbol), (b:Symbol) WHERE a.vkey = {} AND b.vkey = {} AND a.name = 'KEY_OF(9, \\'x\\')' RETURN a.id",
            marker(0, "x.py::f"),
            marker(3, "y.py::g")
        );
        assert_eq!(
            views_named(&text).unwrap().into_iter().collect::<Vec<_>>(),
            [0, 3]
        );
        assert!(views_named("MATCH (s:Symbol) RETURN s.id")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn text_without_a_marker_is_returned_as_it_is() {
        let text = "MATCH (s:Symbol) WHERE s.name = 'it\\'s' RETURN s.id";
        assert!(!has_marker(text));
        assert_eq!(resolve(text, |_, _| unreachable!()).unwrap(), text);
    }
}
