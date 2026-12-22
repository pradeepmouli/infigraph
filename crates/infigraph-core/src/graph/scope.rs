//! The view a statement runs for.
//!
//! A graph can hold several views of one repository, one per linked worktree. Every row and
//! every edge of the code graph carries `views`, a bit per view that holds it, and a
//! statement keeps a row only when its own view's bit is set. [`Scope`] is that bit, and
//! the one place the predicate text comes from.
//!
//! Today a store has one view, [`Scope::SOLE`], and every row has `views = 1`, so a scoped
//! statement returns what the unscoped one did.
//!
//! # Where the predicate goes
//!
//! 1. A node found by scanning a label or by a property gets [`Scope::holds`].
//! 2. An edge that can join two files gets [`Scope::holds`] on the edge: every
//!    `Symbol`-to-`Symbol` table, `IMPORTS`, `DEPENDS_ON`, `MEMBER_OF`, `EXTERNAL_CALL` and
//!    the edge tables language plugins create. Name the edge variable where it had none.
//! 3. An edge inside one file's rows needs none when one end is already scoped: `DEFINES`,
//!    `CONTAINS`, `HAS_STATEMENT`, `HAS_CONCERN`, `HAS_CONFIG`, `CONTAINS_FILE`,
//!    `CONTAINS_FOLDER`.
//! 4. A variable-length pattern gets [`Scope::each_hop`]. A filter on the end node alone
//!    lets a path pass through another view's edge.
//! 5. `OPTIONAL MATCH` and each branch of a `UNION` are scoped on their own.
//!
//! Two invariants make rules 2 and 3 enough, and every writer keeps them: an edge that has
//! a view's bit has both ends with that bit, and the rows of one file version always have
//! the same bits.
//!
//! `tests/scope_leak.rs` holds a second view in the same graph and fails when any read
//! returns a row of it; `tests/scope_guard.rs` fails when a statement names a scoped table
//! without the predicate.

/// The most views one store can hold: `views` is an `INT64`, and bit 63 is its sign.
pub const MAX_VIEWS: u8 = 62;

/// The view a statement runs for. There is no default: a caller that has no scope cannot
/// build a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scope {
    bit: i64,
    /// False for a graph that has no `views` column: the predicates are then `true`.
    filters: bool,
}

impl Scope {
    /// The only view of a store that has one. Used wherever a second view cannot exist
    /// yet.
    pub const SOLE: Scope = Scope {
        bit: 1,
        filters: true,
    };

    /// The one view of a backend whose graph has no `views` column (Neo4j, Cozo). Its
    /// predicates are the literal `true` and its per-hop filter is empty, so a statement
    /// built for any backend stays valid there. Never the scope of the embedded engine.
    pub const UNSCOPED: Scope = Scope {
        bit: 1,
        filters: false,
    };

    /// The scope of view `number`, from 0 to 61.
    pub fn of_view(number: u8) -> anyhow::Result<Scope> {
        anyhow::ensure!(
            number < MAX_VIEWS,
            "view {number} does not exist: one graph holds at most {MAX_VIEWS} views, \
             numbered 0 to {}",
            MAX_VIEWS - 1
        );
        Ok(Scope {
            bit: 1i64 << number,
            filters: true,
        })
    }

    /// The value of `views` on a row only this view holds, and the mask that tests for it.
    pub fn bit(self) -> i64 {
        self.bit
    }

    /// `(s.views & 4) <> 0` for one node or edge variable.
    pub fn holds(self, var: &str) -> String {
        if !self.filters {
            return "true".to_string();
        }
        format!("({var}.views & {}) <> 0", self.bit)
    }

    /// [`holds`](Self::holds) for each variable, joined with ` AND `.
    pub fn holds_all(self, vars: &[&str]) -> String {
        vars.iter()
            .map(|var| self.holds(var))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The per-hop filter of a variable-length pattern, to follow the range:
    /// `-[e:CALLS* 1..3 (r, n | WHERE (r.views & 4) <> 0)]->`.
    pub fn each_hop(self) -> String {
        if !self.filters {
            return String::new();
        }
        format!("(r, n | WHERE {})", self.holds("r"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_view_accepts_zero_to_sixty_one_and_refuses_sixty_two() {
        assert_eq!(Scope::of_view(0).unwrap().bit(), 1);
        assert_eq!(Scope::of_view(61).unwrap().bit(), 1i64 << 61);
        let err = Scope::of_view(62).expect_err("bit 62 is past the last view");
        assert!(err.to_string().contains("at most 62 views"), "{err}");
        assert!(Scope::of_view(63).is_err(), "bit 63 is the sign");
        assert!(Scope::of_view(255).is_err());
    }

    #[test]
    fn every_view_has_its_own_bit() {
        let mut seen = 0i64;
        for number in 0..MAX_VIEWS {
            let bit = Scope::of_view(number).unwrap().bit();
            assert!(bit > 0, "view {number}");
            assert_eq!(seen & bit, 0, "view {number} shares a bit");
            seen |= bit;
        }
    }

    #[test]
    fn the_sole_view_is_view_zero() {
        assert_eq!(Scope::SOLE.bit(), 1);
        assert_eq!(Scope::SOLE, Scope::of_view(0).unwrap());
    }

    #[test]
    fn holds_is_the_bit_test_on_one_variable() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(view_two.holds("s"), "(s.views & 4) <> 0");
        assert_eq!(Scope::SOLE.holds("r"), "(r.views & 1) <> 0");
    }

    #[test]
    fn holds_all_joins_with_and() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(
            view_two.holds_all(&["a", "r"]),
            "(a.views & 4) <> 0 AND (r.views & 4) <> 0"
        );
        assert_eq!(view_two.holds_all(&["a"]), view_two.holds("a"));
    }

    #[test]
    fn a_backend_without_the_column_gets_predicates_that_filter_nothing() {
        assert_eq!(Scope::UNSCOPED.holds("s"), "true");
        assert_eq!(Scope::UNSCOPED.holds_all(&["a", "r"]), "true AND true");
        assert_eq!(Scope::UNSCOPED.each_hop(), "");
        assert_ne!(Scope::UNSCOPED, Scope::SOLE);
    }

    #[test]
    fn each_hop_filters_the_edge_of_every_hop() {
        let view_two = Scope::of_view(2).unwrap();
        assert_eq!(view_two.each_hop(), "(r, n | WHERE (r.views & 4) <> 0)");
    }
}
