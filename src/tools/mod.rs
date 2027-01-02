//! mod.rs
//! tools::mod
//!
//! Registers the args / fs / git / redis / search / sql / sqlite / sys / web domain folders and exposes the single dispatch_tool_call entry point.
//! Routes tool names to handlers and applies args_path resolution plus normalize_tool_result consistently.
//! Keeps the legacy fs_tools / git_tools / search_tools / web_tools module paths as aliases.
//!

mod args;
pub mod fs;
pub mod git;
pub mod redis;
pub mod search;
pub mod sql;
pub mod sqlite;
pub mod sys;
pub mod web;

pub use self::fs as fs_tools;
pub use self::git as git_tools;
pub use self::search as search_tools;
pub use self::web as web_tools;

use crate::core::args_ref::resolve_tool_args;
use crate::core::response::{RawResult, normalize_tool_result};
use crate::tools::args::arg_shape::absorb_arg_shape;
use crate::tools::fs::{
    handle_fs_copy, handle_fs_delete, handle_fs_diff, handle_fs_edit, handle_fs_edit_lines,
    handle_fs_info, handle_fs_lines, handle_fs_mkdir, handle_fs_move, handle_fs_read,
    handle_fs_replace, handle_fs_tree, handle_fs_write,
};
use crate::tools::git::{
    handle_git_add, handle_git_amend, handle_git_commit, handle_git_diff, handle_git_show,
    handle_git_status,
};
use crate::tools::redis::handle_db_redis;
use crate::tools::search::{handle_fs_find, handle_fs_search};
use crate::tools::sql::handle_db_mysql;
use crate::tools::sqlite::handle_db_sqlite;
use crate::tools::sys::handle_os_processes;
use crate::tools::web::{
    handle_web_download, handle_web_extract, handle_web_fetch, handle_web_search,
};
use serde_json::Value;
use std::time::Instant;

// 1. Tool dispatch ------------------------------------------------------------
pub fn dispatch_tool_call(tool_name: &str, args: Option<Value>) -> Value {
    let started = Instant::now();
    let result = match resolve_tool_args(args).and_then(|args| absorb_arg_shape(tool_name, args)) {
        Ok(args) => dispatch_resolved(tool_name, &args),
        Err(error) => RawResult::error(error),
    };

    normalize_tool_result(tool_name, result, started.elapsed())
}
fn dispatch_resolved(tool_name: &str, args: &Value) -> RawResult {
    match tool_name {
        "fs-read" => handle_fs_read(args),
        "fs-lines" => handle_fs_lines(args),
        "fs-write" => handle_fs_write(args),
        "fs-mkdir" => handle_fs_mkdir(args),
        "fs-tree" => handle_fs_tree(args),
        "fs-copy" => handle_fs_copy(args),
        "fs-move" => handle_fs_move(args),
        "fs-delete" => handle_fs_delete(args),
        "fs-search" => handle_fs_search(args),
        "fs-find" => handle_fs_find(args),
        "fs-info" => handle_fs_info(args),
        "fs-edit" => handle_fs_edit(args),
        "fs-edit-lines" => handle_fs_edit_lines(args),
        "fs-replace" => handle_fs_replace(args),
        "fs-diff" => handle_fs_diff(args),
        "git-add" => handle_git_add(args),
        "git-amend" => handle_git_amend(args),
        "git-commit" => handle_git_commit(args),
        "git-diff" => handle_git_diff(args),
        "git-show" => handle_git_show(args),
        "git-status" => handle_git_status(args),
        "web-search" => handle_web_search(args),
        "web-fetch" => handle_web_fetch(args),
        "web-extract" => handle_web_extract(args),
        "web-download" => handle_web_download(args),
        "db-mysql" => handle_db_mysql(args),
        "db-redis" => handle_db_redis(args),
        "db-sqlite" => handle_db_sqlite(args),
        "os-processes" => handle_os_processes(args),
        _ => RawResult::error(format!("Unknown tool: {tool_name}")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_unknown_tool_as_error() {
        let response = dispatch_tool_call("unknown", Some(json!({})));
        assert_eq!(response["isError"], true);
    }
}
