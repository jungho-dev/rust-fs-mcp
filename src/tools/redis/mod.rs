//! mod.rs
//! tools::redis::mod
//!
//! db-redis tool domain: the handler, its gate, the cached per-target session, and reply rendering.
//!

mod command;
mod gate;
mod render;
mod session;

pub use command::handle_db_redis;
pub use session::close_idle_redis_session;
