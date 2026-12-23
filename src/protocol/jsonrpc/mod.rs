//! mod.rs
//! protocol::jsonrpc::mod
//!
//! JSON-RPC transport: the stdio line loop that answers initialize, tools/list, and tools/call.
//!

#[cfg(test)]
mod panic_tests;
pub mod server;
#[cfg(test)]
mod stdio_tests;
