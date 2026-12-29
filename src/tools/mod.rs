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
    handle_compare_two_files, handle_copy_path, handle_create_folder,
    handle_delete_path_permanently, handle_edit_lines_by_number, handle_get_path_info,
    handle_move_path, handle_read_file_lines, handle_read_whole_files,
    handle_replace_pattern_in_files, handle_replace_text_block, handle_show_folder_tree,
    handle_write_file,
};
use crate::tools::git::{
    handle_amend_git_commit, handle_commit_git_staged, handle_show_git_diff,
    handle_show_git_revision, handle_show_git_status, handle_stage_git_changes,
};
use crate::tools::redis::handle_run_redis_command;
use crate::tools::search::{handle_find_paths_by_attributes, handle_search_file_contents};
use crate::tools::sql::handle_query_mysql_readonly;
use crate::tools::sqlite::handle_run_sqlite_sql;
use crate::tools::sys::handle_list_processes;
use crate::tools::web::{
    handle_convert_html_to_text, handle_download_url_to_file, handle_fetch_page_text,
    handle_search_web,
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
        "read-whole-files" => handle_read_whole_files(args),
        "read-file-lines" => handle_read_file_lines(args),
        "write-file" => handle_write_file(args),
        "create-folder" => handle_create_folder(args),
        "show-folder-tree" => handle_show_folder_tree(args),
        "copy-path" => handle_copy_path(args),
        "move-path" => handle_move_path(args),
        "delete-path-permanently" => handle_delete_path_permanently(args),
        "search-file-contents" => handle_search_file_contents(args),
        "find-paths-by-attributes" => handle_find_paths_by_attributes(args),
        "get-path-info" => handle_get_path_info(args),
        "replace-text-block" => handle_replace_text_block(args),
        "edit-lines-by-number" => handle_edit_lines_by_number(args),
        "replace-pattern-in-files" => handle_replace_pattern_in_files(args),
        "compare-two-files" => handle_compare_two_files(args),
        "stage-git-changes" => handle_stage_git_changes(args),
        "amend-git-commit" => handle_amend_git_commit(args),
        "commit-git-staged" => handle_commit_git_staged(args),
        "show-git-diff" => handle_show_git_diff(args),
        "show-git-revision" => handle_show_git_revision(args),
        "show-git-status" => handle_show_git_status(args),
        "search-web" => handle_search_web(args),
        "fetch-page-text" => handle_fetch_page_text(args),
        "convert-html-to-text" => handle_convert_html_to_text(args),
        "download-url-to-file" => handle_download_url_to_file(args),
        "query-mysql-readonly" => handle_query_mysql_readonly(args),
        "run-redis-command" => handle_run_redis_command(args),
        "run-sqlite-sql" => handle_run_sqlite_sql(args),
        "list-processes" => handle_list_processes(args),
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
