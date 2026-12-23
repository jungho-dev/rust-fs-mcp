//! mod.rs
//! tools::sqlite::mod
//!
//! SQLite tool domain: the sqlite-query handler, connection guard, parameter binding, and row rendering.
//!

mod guard;
mod params;
mod query;
mod render;

pub use query::handle_sqlite_query;
