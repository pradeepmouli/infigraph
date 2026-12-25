//! Row ids that name a place in a document by its headings, not by its count.

use std::collections::HashMap;

/// The headings that enclose a line of a document, outermost first.
#[derive(Default)]
pub(crate) struct HeadingPath {
    stack: Vec<(usize, String)>,
}

impl HeadingPath {
    /// A heading of `level` (1 is the outermost) starts here.
    pub(crate) fn enter(&mut self, level: usize, text: &str) {
        self.stack.retain(|(open, _)| *open < level);
        self.stack.push((level, text.to_string()));
    }

    pub(crate) fn render(&self) -> String {
        let texts: Vec<&str> = self.stack.iter().map(|(_, text)| text.as_str()).collect();
        texts.join(" > ")
    }
}

/// Hands out ids under one prefix, no two alike whatever the names are.
pub(crate) struct UniqueIds {
    prefix: String,
    seen: HashMap<String, usize>,
}

impl UniqueIds {
    pub(crate) fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            seen: HashMap::new(),
        }
    }

    /// The id of the next row called `name`: the name, then how many rows had
    /// it before. The ordinal is always there and follows the last `~`, so no
    /// name can spell another row's id.
    pub(crate) fn next(&mut self, name: &str) -> String {
        let name = shortened(name);
        let nth = self.seen.entry(name.clone()).or_default();
        let id = format!("{}{name}~{nth}", self.prefix);
        *nth += 1;
        id
    }

    /// The id of piece `piece` of the row `id`, for a row stored in pieces.
    pub(crate) fn piece(id: &str, piece: usize) -> String {
        format!("{id}.{piece}")
    }
}

/// `name`, or its start and a hash of all of it when it is long: an id is a
/// primary key, and a paragraph above a `---` line reads as a heading. A
/// control character becomes a space, since the id is written in statements.
fn shortened(name: &str) -> String {
    const MAX_BYTES: usize = 512;
    const KEPT_BYTES: usize = 480;
    let name = &name.replace(char::is_control, " ");
    if name.len() <= MAX_BYTES {
        return name.to_string();
    }
    let mut end = KEPT_BYTES;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    // FNV-1a: the ids are stored, so the hash must never change between
    // builds, which the standard library's hasher does not promise. Two names
    // that collide are told apart by their ordinals.
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{}…{hash:016x}", &name[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn path(headings: &[(usize, &str)]) -> String {
        let mut path = HeadingPath::default();
        for (level, text) in headings {
            path.enter(*level, text);
        }
        path.render()
    }

    /// The ids of a document whose sections are `headings`.
    fn ids(headings: &[(usize, &str)]) -> Vec<String> {
        let mut path = HeadingPath::default();
        let mut ids = UniqueIds::new("d.md::chunk_");
        headings
            .iter()
            .map(|(level, text)| {
                path.enter(*level, text);
                ids.next(&path.render())
            })
            .collect()
    }

    fn assert_unique(ids: &[String]) {
        let distinct: HashSet<&String> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len(), "{ids:#?}");
    }

    #[test]
    fn a_heading_closes_those_of_its_level_and_deeper() {
        assert_eq!(path(&[(1, "A"), (2, "B"), (3, "C")]), "A > B > C");
        assert_eq!(path(&[(1, "A"), (2, "B"), (3, "C"), (2, "D")]), "A > D");
        assert_eq!(path(&[(2, "A"), (4, "B"), (1, "C")]), "C");
    }

    #[test]
    fn text_before_the_first_heading_has_an_empty_path() {
        assert_eq!(path(&[]), "");
    }

    #[test]
    fn an_inserted_section_renames_no_other_section() {
        let before = ids(&[(1, "T"), (2, "a"), (2, "b"), (2, "c")]);
        let after = ids(&[(1, "T"), (2, "a"), (2, "new"), (2, "b"), (2, "c")]);
        for id in &before {
            assert!(after.contains(id), "{id} is gone from {after:#?}");
        }
    }

    #[test]
    fn the_same_heading_under_two_parents_has_two_ids() {
        assert_unique(&ids(&[(2, "a"), (3, "body"), (2, "b"), (3, "body")]));
    }

    #[test]
    fn a_repeated_heading_has_an_id_each_time() {
        assert_unique(&ids(&[(2, "a"), (2, "a"), (2, "a")]));
    }

    /// Two paths can render alike, and a heading can spell another one's
    /// ordinal. A duplicate id makes the store's bulk copy fail.
    #[test]
    fn headings_that_imitate_an_id_still_get_their_own() {
        assert_unique(&ids(&[(1, "a"), (2, "b"), (1, "a > b")]));
        assert_unique(&ids(&[
            (2, "a"),
            (2, "a"),
            (2, "a~1"),
            (2, "a~0"),
            (2, "a~0"),
        ]));
    }

    #[test]
    fn the_pieces_of_a_split_section_are_apart_from_every_section() {
        let mut names = UniqueIds::new("d.md::chunk_");
        let mut all = Vec::new();
        for heading in ["a", "a", "a~0", "a~0.1"] {
            let id = names.next(heading);
            all.extend((0..3).map(|n| UniqueIds::piece(&id, n)));
            all.push(id);
        }
        assert_unique(&all);
    }

    /// A paragraph over a `---` rule reads as a heading, however long it is.
    #[test]
    fn an_overlong_name_is_cut_and_stays_distinct() {
        let long = "é".repeat(5_000);
        let got = ids(&[
            (2, &format!("{long}x")),
            (2, &format!("{long}y")),
            (2, &format!("{long}y")),
        ]);
        assert_unique(&got);
        for id in &got {
            assert!(id.len() < 700, "{} bytes", id.len());
        }
        // Not by position alone: the last one keeps its id without the first.
        let without = ids(&[(2, &format!("{long}y"))]);
        assert_eq!(without[0], got[1]);
    }

    #[test]
    fn a_control_character_does_not_reach_the_id() {
        let got = ids(&[(2, "a\tb"), (2, "a b"), (2, "a\u{0}b")]);
        assert_unique(&got);
        assert!(got.iter().all(|id| !id.contains(char::is_control)));
    }

    /// The embedding sidecar finds a chunk's file by the first `::chunk_`.
    #[test]
    fn the_prefix_is_kept_whole() {
        for id in ids(&[(2, "x::chunk_7"), (2, "")]) {
            assert_eq!(id.split("::chunk_").next(), Some("d.md"));
        }
    }

    /// A document without headings keeps `::chunk_<n>`, and so does a store
    /// from before heading ids until each file is next edited.
    #[test]
    fn a_heading_id_is_never_a_positional_one() {
        assert_ne!(ids(&[(2, "3")])[0], "d.md::chunk_3");
    }
}
