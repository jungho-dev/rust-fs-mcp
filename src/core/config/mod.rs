//! mod.rs
//! core::config::mod
//!
//! Path resolution, config.toml settings, and the per-host MCP client policy.
//! The path helpers in paths and nearby stay reachable as core::config::<fn> through the re-exports.
//!

pub mod client;
mod nearby;
mod paths;
pub mod redis;
pub mod settings;

pub use nearby::describe_nearby;
pub use paths::*;
