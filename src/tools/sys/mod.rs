//! mod.rs
//! tools::sys::mod
//!
//! System tool domain: the list-processes handler over the in-process Windows process table.
//!

mod proc;

pub use proc::handle_list_processes;
