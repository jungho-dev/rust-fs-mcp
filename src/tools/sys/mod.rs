//! mod.rs
//! tools::sys::mod
//!
//! System tool domain: the proc-list handler over the in-process Windows process table.
//!

mod proc;

pub use proc::handle_proc_list;
