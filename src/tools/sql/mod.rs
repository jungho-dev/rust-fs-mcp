//! mod.rs
//! tools::sql::mod
//!
//! SQL tool domain: the db-mysql handler, its read-only gate, the cached session, and result rendering.
//!

mod gate;
mod query;
mod render;
mod session;

pub use query::handle_db_mysql;
pub use session::close_idle_session;
