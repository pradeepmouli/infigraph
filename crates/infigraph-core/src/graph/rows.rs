//! The one place a query result becomes rows.

use kuzu::{QueryResult, Value};

/// The rows of a query result, one `Vec<Value>` each, converted as they are read.
///
/// lbug yields each row as a `Result`. A cell it cannot convert (an out-of-range date,
/// timestamp, decimal or interval, or invalid JSON) panics here, as lbug up to 0.20 did
/// itself. No column of this schema has one of those types.
pub struct Rows<'db>(QueryResult<'db>);

impl<'db> From<QueryResult<'db>> for Rows<'db> {
    fn from(result: QueryResult<'db>) -> Self {
        Self(result)
    }
}

impl Iterator for Rows<'_> {
    type Item = Vec<Value>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = self.0.next()?;
        Some(row.unwrap_or_else(|e| panic!("lbug returned a cell it cannot convert: {e}")))
    }
}
