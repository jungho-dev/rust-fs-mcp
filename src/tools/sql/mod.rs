//! mod.rs
//! tools::sql::mod
//!
//! SQL tool domain: the query-mysql-readonly handler, its read-only gate, the cached session, and result rendering.
//!

mod gate;
mod query;
mod render;
mod session;

pub use query::handle_query_mysql_readonly;
pub use session::close_idle_session;
