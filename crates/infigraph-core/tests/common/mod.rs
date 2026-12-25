//! Shared integration-test harness. Each test crate compiles this module
//! separately and uses only part of it.
#![allow(dead_code)]

pub mod cli;
pub mod daemon;
pub mod registry;
pub mod stdio;
pub mod ts_fixture;
pub mod two_views;
pub mod view_dump;
