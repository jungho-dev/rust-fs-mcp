//! dir.rs
//! tools::fs::dir
//!
//! create-folder and show-folder-tree handlers with the native recursive walk and exclude-pattern matching.
//!

use super::shared::{path_touched, usize_field};
use crate::core::batch::{
    create_batch_response, parallel_plan, run_batch_mutation, run_batch_parallel,
};
use crate::core::config::{describe_nearby, target_path};
use crate::core::response::RawResult;
use crate::tools::args::common::{bool_field, path_in_heavy_dir, readable_path};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::Path;

// 못 읽은 하위 폴더 안내의 이름 수 상한
const SHOWN_UNREADABLE: usize = 5;

// 1. Directory tools ----------------------------------------------------------
pub fn handle_create_folder(args: &Value) -> RawResult {
    let Some(paths) = args.get("paths").and_then(Value::as_array) else {
        return RawResult::error("paths must be an array (e.g. paths:[\"C:/absolute/path\"])");
    };

    let items = paths
        .iter()
        .filter_map(Value::as_str)
        .map(|path| json!({ "path": path }))
        .collect::<Vec<_>>();
    let results = run_batch_mutation(&items, path_touched, mkdir_item);
    create_batch_response("create-folder", results, false)
}
pub fn handle_show_folder_tree(args: &Value) -> RawResult {
    let allow_missing = bool_field(args, "allowMissing", false);
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let results = run_batch_parallel(items, parallel_plan(), move |item| {
        list_dir_item(item, allow_missing)
    });
    create_batch_response("show-folder-tree", results, true)
}
fn mkdir_item(item: &Value) -> RawResult {
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };

    let path = match target_path(path) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    match fs::create_dir_all(&path) {
        Ok(()) => RawResult::structured(
            format!("Created directory {}", path.display()),
            json!({ "path": path.display().to_string() }),
        ),
        Err(error) => RawResult::error(format!("Failed to create {}: {error}", path.display())),
    }
}
fn list_dir_item(item: &Value, allow_missing: bool) -> RawResult {
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };

    let path = match readable_path(path) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let Ok(metadata) = fs::metadata(&path) else {
        if allow_missing {
            return RawResult::structured(
                format!("Missing directory: {}", path.display()),
                json!({ "path": path.display().to_string(), "missing": true }),
            );
        }
        return RawResult::error(format!(
            "Directory does not exist: {}{}",
            path.display(),
            describe_nearby(&path)
        ));
    };
    if !metadata.is_dir() {
        return RawResult::error(format!("Path is not a directory: {}", path.display()));
    }
    let depth = usize_field(item, "depth", 2);
    // No default cap: an omitted maxEntries returns every entry within depth.
    let max_entries = usize_field(item, "maxEntries", usize::MAX);
    let include_files = bool_field(item, "includeFiles", true);
    let mut excludes = item
        .get("excludePatterns")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // search-file-contents와 동일한 기본 제외: 대형 산출물 디렉터리는 리스팅 노이즈와
    // maxEntries 소진의 주범. 대상 경로가 그 내부이거나 noDefaultExcludes:true면 끈다.
    let own_excludes = excludes.len();
    if !bool_field(item, "noDefaultExcludes", false) && !path_in_heavy_dir(&path) {
        excludes.extend(["node_modules/", "target/", ".git/"].map(str::to_string));
    }
    if max_entries == 0 {
        return dir_list_result(&path, Vec::new(), true, None);
    }
    // Collect max+1 entries so "exactly max" and "actually truncated" are distinguishable
    // (the previous len >= max check reported a false positive at the boundary).
    let (listing, backend) = match list_dir_native(
        &path,
        depth,
        max_entries.saturating_add(1),
        include_files,
        &excludes,
    ) {
        Ok(listing) => (listing, Some("native-rust")),
        Err(error) => return RawResult::error(error),
    };
    let Listing {
        mut entries,
        unreadable,
    } = listing;
    let truncated = entries.len() > max_entries;
    entries.truncate(max_entries);

    let note = if entries.is_empty() && depth > 0 {
        let (asked, defaults) = excludes.split_at(own_excludes);
        describe_unlisted(&path, &ExcludeSet::new(asked), &ExcludeSet::new(defaults))
    } else {
        None
    };
    let mut result = dir_list_result(&path, entries, truncated, backend);
    if let Some(note) = note
        && let Some(Value::String(text)) = result.content[0].get_mut("text")
    {
        text.push_str(&note);
    }
    if let Some(structured) = result.structured.as_mut()
        && let Some(Value::String(text)) = result.content[0].get_mut("text")
        && !unreadable.is_empty()
    {
        structured["unreadable"] = json!(unreadable.len());
        text.push_str(&describe_unreadable(&unreadable));
    }
    result
}
// 빈 목록이 말하지 않은 기본 제외 폴더
fn describe_unlisted(path: &Path, asked: &ExcludeSet, defaults: &ExcludeSet) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| defaults.matches(name, name, true) && !asked.matches(name, name, true))
        .map(|name| format!("{name}/"))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    Some(format!(
        "[0 entries, but {} hidden by default (noDefaultExcludes: true)]",
        names.join(", ")
    ))
}
fn describe_unreadable(unreadable: &[String]) -> String {
    let shown = &unreadable[..unreadable.len().min(SHOWN_UNREADABLE)];
    let left = unreadable.len() - shown.len();
    let more = if left > 0 {
        format!(", and {left} more")
    } else {
        String::new()
    };
    format!("\n[not listed: {}{more}]", shown.join(", "))
}
fn dir_list_result(
    path: &Path,
    entries: Vec<String>,
    truncated: bool,
    backend: Option<&str>,
) -> RawResult {
    // The entry list ships in the text body once; structured carries metadata only instead of
    // re-sending every entry as a JSON array.
    let cap = entries.iter().map(|item| item.len() + 1).sum::<usize>();
    let mut text = String::with_capacity(cap);
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(entry);
    }
    let mut structured = json!({
        "path": path.display().to_string(),
        "entryCount": entries.len(),
        "truncated": truncated
    });
    if let Some(backend) = backend {
        structured["backend"] = json!(backend);
    }
    let mut result = RawResult::structured(format!("{}:\n{}", path.display(), text), structured);
    if let Some(backend) = backend {
        result.meta.insert("backend".to_string(), json!(backend));
    }
    result
}
// 2. Native directory walk ----------------------------------------------------
#[derive(Default)]
struct Listing {
    entries: Vec<String>,
    // 못 읽은 하위 폴더와 까닭
    unreadable: Vec<String>,
}
fn list_dir_native(
    path: &Path,
    depth: usize,
    max_entries: usize,
    include_files: bool,
    excludes: &[String],
) -> Result<Listing, String> {
    let mut listing = Listing::default();
    if depth == 0 || max_entries == 0 {
        return Ok(listing);
    }
    let excludes = ExcludeSet::new(excludes);
    let ctx = DirCollect {
        root: path,
        max_depth: depth,
        max_entries,
        include_files,
        excludes: &excludes,
    };

    collect_dir_entries(&ctx, path, 1, &mut listing)
        .map_err(|error| format!("Failed to list {}: {error}", path.display()))?;
    listing.entries.sort();
    Ok(listing)
}
struct DirCollect<'a> {
    root: &'a Path,
    max_depth: usize,
    max_entries: usize,
    include_files: bool,
    excludes: &'a ExcludeSet,
}
fn collect_dir_entries(
    ctx: &DirCollect<'_>,
    dir: &Path,
    current_depth: usize,
    listing: &mut Listing,
) -> io::Result<()> {
    if listing.entries.len() >= ctx.max_entries {
        return Ok(());
    }
    let mut dir_entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    // 전역 정렬(list_dir_native)이 최종 순서를 잡으므로, 절단이 없을 때(maxEntries 무제한)는
    // 디렉터리별 정렬을 건너뛴다(이중 정렬 제거).
    if ctx.max_entries != usize::MAX {
        dir_entries.sort_by_cached_key(|entry| entry.file_name());
    }

    let entries = &mut listing.entries;
    let mut children = Vec::new();
    for entry in dir_entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        let is_dir = file_type.is_dir();
        let Some(mut rel) = native_entry_name(ctx.root, &path, is_dir) else {
            continue;
        };
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if ctx.excludes.matches(&rel, name, is_dir) {
            continue;
        }
        if is_dir {
            entries.push(rel);
            if current_depth < ctx.max_depth {
                children.push(path);
            }
        } else if file_type.is_symlink() {
            // 링크는 들어가지 않는 항목 (폴더 목록에서는 파일 링크 제외)
            let to_folder = || fs::metadata(&path).map_or(true, |target| target.is_dir());
            if ctx.include_files || to_folder() {
                rel.push('@');
                entries.push(rel);
            }
        } else if ctx.include_files && file_type.is_file() {
            entries.push(rel);
        }
        if entries.len() >= ctx.max_entries {
            return Ok(());
        }
    }
    for child in children {
        // 못 읽는 하위 폴더는 나머지 목록을 막지 않는다
        if let Err(error) = collect_dir_entries(ctx, &child, current_depth + 1, listing) {
            let name = native_entry_name(ctx.root, &child, true).unwrap_or_default();
            listing.unreadable.push(format!("{name} ({error})"));
        }
        if listing.entries.len() >= ctx.max_entries {
            return Ok(());
        }
    }
    Ok(())
}
fn native_entry_name(root: &Path, path: &Path, is_dir: bool) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let cow = rel.to_string_lossy();
    let needs_replace = cfg!(windows) && cow.contains('\\');
    let extra = if is_dir { 1 } else { 0 };
    let mut out = String::with_capacity(cow.len() + extra);
    if needs_replace {
        for ch in cow.chars() {
            out.push(if ch == '\\' { '/' } else { ch });
        }
    } else {
        out.push_str(&cow);
    }
    if is_dir {
        out.push('/');
    }
    Some(out)
}
// 3. Exclude pattern matching -------------------------------------------------
struct ExcludeSet {
    patterns: Vec<ExcludePattern>,
}
impl ExcludeSet {
    fn new(patterns: &[String]) -> Self {
        Self {
            patterns: patterns
                .iter()
                .map(|pattern| pattern.replace('\\', "/"))
                .filter(|pattern| !pattern.trim().is_empty())
                .map(ExcludePattern::new)
                .collect(),
        }
    }
    fn matches(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.matches(rel, name, is_dir))
    }
}
struct ExcludePattern {
    text: String,
    dir_only: bool,
    glob: CompiledWildcard,
    rest: Option<ExcludeRest>,
}
struct ExcludeRest {
    text: String,
    glob: CompiledWildcard,
}
impl ExcludePattern {
    fn new(pattern: String) -> Self {
        let pattern = pattern.trim().to_string();
        let dir_only = pattern.ends_with('/');
        let text = pattern.trim_matches('/').to_string();
        let rest = text.strip_prefix("**/").map(|rest| ExcludeRest {
            text: rest.to_string(),
            glob: CompiledWildcard::new(rest),
        });
        Self {
            glob: CompiledWildcard::new(&text),
            text,
            dir_only,
            rest,
        }
    }
    fn matches(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let rel = rel.trim_end_matches('/');
        if self.text == rel || self.text == name {
            return true;
        }
        if let Some(rest) = &self.rest
            && (rest.text == name || rest.glob.matches(name) || rest.glob.matches(rel))
        {
            return true;
        }
        self.glob.matches(rel) || self.glob.matches(name)
    }
}
struct CompiledWildcard {
    pattern_chars: Vec<char>,
    // When the pattern is all ASCII compare against byte slices directly without a per-match `Vec<char>` allocation.
    pattern_bytes: Option<Vec<u8>>,
}
impl CompiledWildcard {
    fn new(pattern: &str) -> Self {
        let pattern_bytes = pattern.is_ascii().then(|| pattern.as_bytes().to_vec());
        Self {
            pattern_chars: pattern.chars().collect(),
            pattern_bytes,
        }
    }
    fn matches(&self, value: &str) -> bool {
        if let Some(bytes) = &self.pattern_bytes
            && value.is_ascii()
        {
            return match_glob_bytes(bytes, value.as_bytes());
        }
        let value_chars: Vec<char> = value.chars().collect();
        match_glob_chars(&self.pattern_chars, &value_chars)
    }
}
fn match_glob_bytes(pattern: &[u8], value: &[u8]) -> bool {
    let mut pi = 0usize;
    let mut vi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_vi = 0usize;

    while vi < value.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == value[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(index) = star_pi {
            pi = index + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}
fn match_glob_chars(pattern: &[char], value: &[char]) -> bool {
    let mut pi = 0usize;
    let mut vi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_vi = 0usize;

    while vi < value.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == value[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(index) = star_pi {
            pi = index + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::make_temp_dir;
    use std::time::{SystemTime, UNIX_EPOCH};

    // 권한 없이 만드는 폴더 링크 (Windows는 junction)
    #[cfg(windows)]
    fn link_folder(target: &Path, link: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(unix)]
    fn link_folder(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
    #[cfg(windows)]
    fn unlink_folder(link: &Path) {
        fs::remove_dir(link).unwrap();
    }
    #[cfg(unix)]
    fn unlink_folder(link: &Path) {
        fs::remove_file(link).unwrap();
    }
    #[test]
    fn dir_list_truncated_only_when_entries_exceed_max() {
        let dir = make_temp_dir("rust-fs-mcp-dirlist-trunc");
        for index in 0..3 {
            std::fs::write(dir.join(format!("f{index}.txt")), "x").unwrap();
        }
        let exact = list_dir_item(
            &json!({ "path": dir.display().to_string(), "maxEntries": 3 }),
            false,
        );
        let exact_meta = exact.structured.as_ref().unwrap();
        assert_eq!(exact_meta["truncated"], false, "{exact_meta:?}");
        assert_eq!(exact_meta["entryCount"], 3);
        let capped = list_dir_item(
            &json!({ "path": dir.display().to_string(), "maxEntries": 2 }),
            false,
        );
        let capped_meta = capped.structured.as_ref().unwrap();
        assert_eq!(capped_meta["truncated"], true, "{capped_meta:?}");
        assert_eq!(capped_meta["entryCount"], 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn missing_directory_names_the_closest_entries() {
        let dir = make_temp_dir("rust-fs-mcp-dirlist-missing");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        let missing = dir.join("script").display().to_string();
        let expected = format!(
            "Error: Directory does not exist: {missing}; nearest existing folder: {}; closest entries: scripts/",
            dir.display()
        );
        let result = list_dir_item(&json!({ "path": missing }), false);
        assert!(result.is_error);
        assert_eq!(result.content[0]["text"], expected);
        let allowed = list_dir_item(&json!({ "path": missing }), true);
        assert_eq!(
            allowed.content[0]["text"],
            format!("Missing directory: {missing}")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dir_list_excludes_with_native_backend() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-dir-list-test-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));

        fs::create_dir_all(dir.join("target")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("target").join("skip.txt"), "skip").unwrap();
        fs::write(dir.join("src").join("keep.txt"), "keep").unwrap();

        let result = handle_show_folder_tree(&json!({
            "items": [{
                "path": dir.display().to_string(),
                "depth": 2,
                "includeFiles": true,
                "excludePatterns": ["target"]
            }]
        }));
        assert!(!result.is_error, "{result:?}");
        let structured = result.structured.unwrap();
        // Compact batch entries are {index, ok, data}; the entry list itself lives in text.
        let inner = &structured["results"][0]["data"];
        assert_eq!(inner["backend"], "native-rust");
        assert_eq!(inner["entryCount"], 2);
        let text = result.content[0]["text"].as_str().unwrap();
        // 루트 경로 제거 후 엔트리 검사
        let entries = text.replace(&dir.display().to_string(), "");
        assert!(entries.contains("src/"), "{text}");
        assert!(entries.contains("src/keep.txt"), "{text}");
        assert!(!entries.contains("target"), "{text}");

        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn empty_listing_names_what_it_left_out() {
        // target/ 밖이라야 기본 제외 적용
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let dir = std::env::temp_dir().join(format!("rfm-dir-unlisted-{}", stamp.as_nanos()));
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        let root = dir.display().to_string();
        let text_of = |item: Value| {
            let listed = list_dir_item(&item, false);
            listed.content[0]["text"].as_str().unwrap().to_string()
        };
        assert_eq!(
            text_of(json!({ "path": root })),
            format!(
                "{root}:\n[0 entries, but .git/, node_modules/ hidden by default (noDefaultExcludes: true)]"
            )
        );
        // 직접 뺀 이름은 안내하지 않음
        let asked = json!({ "path": root, "excludePatterns": ["node_modules", ".git"] });
        assert_eq!(text_of(asked), format!("{root}:\n"));
        let empty = dir.join("node_modules").join("x").display().to_string();
        assert_eq!(text_of(json!({ "path": empty })), format!("{empty}:\n"));
        fs::write(dir.join("a.txt"), "a").unwrap();
        assert_eq!(text_of(json!({ "path": root })), format!("{root}:\na.txt"));
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn links_are_listed_with_a_mark_and_never_entered() {
        let dir = make_temp_dir("rust-fs-mcp-dir-links");
        fs::write(dir.join("b.txt"), "b").unwrap();
        fs::create_dir_all(dir.join("loop0/inside")).unwrap();
        fs::create_dir_all(dir.join("gone")).unwrap();
        for (link, target) in [("jn", "loop0"), ("loop", ""), ("dead", "gone")] {
            link_folder(&dir.join(target), &dir.join(link));
        }
        fs::remove_dir(dir.join("gone")).unwrap();
        let root = dir.display().to_string();
        let listed = |extra: Value| {
            let mut item = json!({ "path": root, "depth": 4 });
            item.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let listed = list_dir_item(&item, false);
            let count = listed.structured.as_ref().unwrap()["entryCount"].clone();
            let text = listed.content[0]["text"].as_str().unwrap();
            let entries = text.lines().skip(1).collect::<Vec<_>>().join(" ");
            (entries, count.as_u64().unwrap())
        };
        assert_eq!(
            listed(json!({})),
            ("b.txt dead@ jn@ loop0/ loop0/inside/ loop@".to_string(), 6)
        );
        assert_eq!(
            listed(json!({ "includeFiles": false })),
            ("dead@ jn@ loop0/ loop0/inside/ loop@".to_string(), 5)
        );
        assert_eq!(
            listed(json!({ "excludePatterns": ["jn", "loop*"] })),
            ("b.txt dead@".to_string(), 2)
        );
        for link in ["jn", "loop", "dead"] {
            unlink_folder(&dir.join(link));
        }
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dir_list_hides_heavy_dirs_by_default() {
        // 시작 경로가 heavy dir 밖일 때만 기본 제외가 주입되므로 target/ 하위가 아닌
        // 시스템 temp에 만들고, noDefaultExcludes:true로 다시 보이는 것까지 확인한다.
        let dir = std::env::temp_dir().join(format!(
            "rust-fs-mcp-dirlist-heavy-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("node_modules")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();

        let hidden = handle_show_folder_tree(&json!({
            "items": [{ "path": dir.display().to_string(), "depth": 2 }]
        }));
        assert!(!hidden.is_error, "{hidden:?}");
        let text = hidden.content[0]["text"].as_str().unwrap();
        assert!(text.contains("src/"), "{text}");
        assert!(!text.contains("node_modules"), "{text}");
        assert!(!text.contains(".git"), "{text}");

        let listed = handle_show_folder_tree(&json!({
            "items": [{ "path": dir.display().to_string(), "depth": 2, "noDefaultExcludes": true }]
        }));
        assert!(!listed.is_error, "{listed:?}");
        let text = listed.content[0]["text"].as_str().unwrap();
        assert!(text.contains("node_modules/"), "{text}");
        assert!(text.contains(".git/"), "{text}");

        fs::remove_dir_all(&dir).unwrap();
    }
    // 공유 없이 연 폴더는 목록을 못 읽는다 (ACL 거부는 백업 권한이 무시)
    #[cfg(windows)]
    fn block_listing(dir: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(0);
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(dir).unwrap()
    }
    #[cfg(unix)]
    fn block_listing(dir: &Path) -> fs::File {
        use std::os::unix::fs::PermissionsExt;
        let held = fs::File::open(dir).unwrap();
        held.set_permissions(fs::Permissions::from_mode(0o000))
            .unwrap();
        held
    }
    #[cfg(windows)]
    fn unblock_listing(held: fs::File) {
        drop(held);
    }
    #[cfg(unix)]
    fn unblock_listing(held: fs::File) {
        use std::os::unix::fs::PermissionsExt;
        held.set_permissions(fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    #[test]
    fn unreadable_subfolder_does_not_hide_the_rest() {
        let dir = make_temp_dir("rust-fs-mcp-dir-denied");
        let locked = dir.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(dir.join("open")).unwrap();
        fs::write(dir.join("open/a.txt"), "a").unwrap();
        let root = dir.display().to_string();
        let held = block_listing(&locked);
        // root 는 권한을 무시
        let is_blocked = cfg!(windows) || fs::read_dir(&locked).is_err();
        let listed = list_dir_item(&json!({ "path": root }), false);
        let alone = list_dir_item(&json!({ "path": locked.display().to_string() }), false);
        unblock_listing(held);
        if is_blocked {
            assert!(!listed.is_error, "{listed:?}");
            let text = listed.content[0]["text"].as_str().unwrap();
            let start = format!("{root}:\nlocked/\nopen/\nopen/a.txt\n[not listed: locked/ (");
            assert!(text.starts_with(&start), "{text}");
            let structured = listed.structured.as_ref().unwrap();
            assert_eq!(structured["entryCount"], 3);
            assert_eq!(structured["unreadable"], 1);
            // 요청한 폴더 자체는 오류
            assert!(alone.is_error, "{alone:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
