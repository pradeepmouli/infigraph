//! What a document edit changes among the rows a store already holds.

use std::collections::{HashMap, HashSet};

/// A row the store can compare with the one it holds under the same id.
pub(crate) trait StoredRow {
    fn id(&self) -> &str;
    /// Every column but the id and the position ones.
    fn same_content(&self, other: &Self) -> bool;
    /// The integer columns that say where in the document the row is.
    fn same_position(&self, other: &Self) -> bool;
}

/// The writes that turn the stored rows of a document into its new ones.
#[derive(Debug)]
pub(crate) struct RowDiff<'a, T> {
    /// Ids to delete: gone from the document, or about to be written anew.
    pub delete: Vec<&'a str>,
    /// Rows to copy in, after the deletes.
    pub insert: Vec<&'a T>,
    /// Rows whose text is as stored and whose position is not: set the
    /// integer columns, never a string.
    pub moved: Vec<&'a T>,
}

/// Two new rows share this id, so a copy of them would fail part way.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DuplicateId(pub String);

impl std::fmt::Display for DuplicateId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "two rows of a document have the id '{}'", self.0)
    }
}

impl std::error::Error for DuplicateId {}

pub(crate) fn diff_rows<'a, T: StoredRow>(
    stored: &'a [T],
    fresh: &'a [T],
) -> Result<RowDiff<'a, T>, DuplicateId> {
    let mut fresh_ids: HashSet<&str> = HashSet::with_capacity(fresh.len());
    if let Some(twice) = fresh.iter().find(|row| !fresh_ids.insert(row.id())) {
        return Err(DuplicateId(twice.id().to_string()));
    }
    let held: HashMap<&str, &T> = stored.iter().map(|row| (row.id(), row)).collect();

    let mut diff = RowDiff {
        delete: stored
            .iter()
            .map(T::id)
            .filter(|id| !fresh_ids.contains(id))
            .collect(),
        insert: Vec::new(),
        moved: Vec::new(),
    };
    for row in fresh {
        match held.get(row.id()) {
            None => diff.insert.push(row),
            Some(old) if !old.same_content(row) => {
                diff.delete.push(row.id());
                diff.insert.push(row);
            }
            Some(old) if !old.same_position(row) => diff.moved.push(row),
            Some(_) => {}
        }
    }
    Ok(diff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Row(&'static str, &'static str, usize);

    impl StoredRow for Row {
        fn id(&self) -> &str {
            self.0
        }
        fn same_content(&self, other: &Self) -> bool {
            self.1 == other.1
        }
        fn same_position(&self, other: &Self) -> bool {
            self.2 == other.2
        }
    }

    type Ids = Vec<&'static str>;

    fn diff(stored: &[Row], fresh: &[Row]) -> (Ids, Ids, Ids) {
        let own = |id: &str| -> &'static str {
            stored
                .iter()
                .chain(fresh)
                .map(|r| r.0)
                .find(|known| *known == id)
                .unwrap()
        };
        let d = diff_rows(stored, fresh).unwrap();
        (
            d.delete.iter().map(|id| own(id)).collect(),
            d.insert.iter().map(|r| r.0).collect(),
            d.moved.iter().map(|r| r.0).collect(),
        )
    }

    #[test]
    fn an_unchanged_row_is_not_written() {
        let rows = [Row("a", "text", 1), Row("b", "text", 2)];
        assert_eq!(diff(&rows, &rows), (vec![], vec![], vec![]));
    }

    #[test]
    fn a_first_index_inserts_every_row() {
        let fresh = [Row("a", "x", 1), Row("b", "y", 2)];
        assert_eq!(diff(&[], &fresh), (vec![], vec!["a", "b"], vec![]));
    }

    #[test]
    fn a_row_gone_from_the_document_is_deleted() {
        let stored = [Row("a", "x", 1), Row("b", "y", 2)];
        assert_eq!(diff(&stored, &stored[..1]), (vec!["b"], vec![], vec![]));
        assert_eq!(diff(&stored, &[]), (vec!["a", "b"], vec![], vec![]));
    }

    #[test]
    fn an_edited_row_is_deleted_and_inserted_even_if_it_also_moved() {
        let stored = [Row("a", "x", 1), Row("b", "y", 2)];
        let fresh = [Row("a", "x2", 1), Row("b", "y2", 3)];
        assert_eq!(
            diff(&stored, &fresh),
            (vec!["a", "b"], vec!["a", "b"], vec![])
        );
    }

    #[test]
    fn a_row_that_only_moved_is_neither_deleted_nor_inserted() {
        let stored = [Row("a", "x", 1), Row("b", "y", 2)];
        let fresh = [Row("a", "x", 1), Row("new", "n", 2), Row("b", "y", 3)];
        assert_eq!(diff(&stored, &fresh), (vec![], vec!["new"], vec!["b"]));
    }

    #[test]
    fn two_new_rows_with_one_id_are_refused_before_anything_is_written() {
        let fresh = [Row("a", "x", 1), Row("b", "y", 2), Row("a", "z", 3)];
        assert_eq!(
            diff_rows(&[], &fresh).unwrap_err(),
            DuplicateId("a".to_string())
        );
    }
}
