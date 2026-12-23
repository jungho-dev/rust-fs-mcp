//! mod.rs
//! tools::args::mod
//!
//! Argument handling shared by every tool domain: shape absorption before dispatch and the common field readers.
//!

mod arg_check;
pub(super) mod arg_shape;
pub(super) mod common;
#[cfg(test)]
mod dispatch_tests;
