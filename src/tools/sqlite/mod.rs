//! mod.rs
//! tools::sqlite::mod
//!
//! SQLite tool domain: the db-sqlite handler, connection guard, parameter binding, and row rendering.
//!

mod guard;
mod params;
mod query;
mod render;

pub use query::handle_db_sqlite;
