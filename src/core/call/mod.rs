//! mod.rs
//! core::call::mod
//!
//! Tool-call plumbing shared by every handler: args_path indirection, batch execution, request cancellation, the call budget, and the response envelope.
//!

pub mod args_ref;
pub mod batch;
pub mod budget;
pub mod cancel;
pub mod response;
