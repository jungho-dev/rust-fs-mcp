//! mod.rs
//! tools::git::mod
//!
//! Collection of git tool handlers that invoke the git CLI resolved from PATH.
//! cwd / status / add / commit / amend / diff / show all preserve the structuredContent key contract.
//! Submodules: repo (runner, toplevel), scope (requested folder, path names), content (file text in git output),
//! snapshot (index and HEAD without a git run), worktree, commit, inspect.
//!

mod commit;
mod content;
mod inspect;
mod repo;
mod scope;
mod snapshot;
mod worktree;

pub use commit::{handle_amend_git_commit, handle_commit_git_staged};
pub use inspect::{handle_show_git_diff, handle_show_git_revision};
pub use worktree::{handle_show_git_status, handle_stage_git_changes};
