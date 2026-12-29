//! mod.rs
//! tools::sqlite::mod
//!
//! SQLite tool domain: the run-sqlite-sql handler, connection guard, parameter binding, and row rendering.
//!

mod guard;
mod params;
mod query;
mod render;

pub use query::handle_run_sqlite_sql;
