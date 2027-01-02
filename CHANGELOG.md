# Changelog

## Recent Changes

1. **0.5.7**
    - Every tool name starts with its area, `fs-`, `git-`, `web-`, `db-`, or `os-`, so tools of one kind stand together in a list, and the names are shorter. The names of 0.5.3 to 0.5.6 are gone and answer `Unknown tool`, so permission rules, deny lists, hook matchers, and `defer` need the new names:
        1) files: `read-whole-files` → `fs-read`, `read-file-lines` → `fs-lines`, `write-file` → `fs-write`, `replace-text-block` → `fs-edit`, `edit-lines-by-number` → `fs-edit-lines`, `replace-pattern-in-files` → `fs-replace`, `compare-two-files` → `fs-diff`;
        2) folders and paths: `create-folder` → `fs-mkdir`, `show-folder-tree` → `fs-tree`, `copy-path` → `fs-copy`, `move-path` → `fs-move`, `delete-path-permanently` → `fs-delete`, `get-path-info` → `fs-info`;
        3) search: `search-file-contents` → `fs-search`, `find-paths-by-attributes` → `fs-find`;
        4) git: `show-git-status` → `git-status`, `show-git-diff` → `git-diff`, `show-git-revision` → `git-show`, `stage-git-changes` → `git-add`, `commit-git-staged` → `git-commit`, `amend-git-commit` → `git-amend`;
        5) web: `search-web` → `web-search`, `fetch-page-text` → `web-fetch`, `convert-html-to-text` → `web-extract`, `download-url-to-file` → `web-download`;
        6) databases and processes: `run-sqlite-sql` → `db-sqlite`, `query-mysql-readonly` → `db-mysql`, `run-redis-command` → `db-redis`, `list-processes` → `os-processes`.
    - Arguments and results are unchanged. The entries of 0.5.6 and earlier keep the names of their time; [Coming From 0.4.x](#coming-from-04x) uses the new ones.
    - In the library crate, the public handler functions follow the new names too, such as `handle_replace_text_block` → `handle_fs_edit`.
    - `web-search` with `auto` asks Yandex first, then DuckDuckGo, Seznam, and Google last, because Google ends the whole-web search it used on 2027-01-01.
    - An `OR` in a query reaches Yandex as its own `|`; before, `site:a OR site:b` found nothing there.
    - When a search with `engine` `google` fails, the hint suggests switching the engine.
    - `fs-read` sends a photographic `png` or lossless `webp` over 300,000 bytes as a quality 90 `webp` copy (`lossyFrom`, `lossy copy of N bytes` in the item line); text and UI pictures stay lossless, a `png` as lossless `webp` when that is smaller. The file on disk is not changed.
2. **0.5.6**
    - `write-file` keeps the CRLF line endings of the file it rewrites when the content comes with LF only; before, the whole file turned into LF. Content that holds a CRLF, or starts with `#!`, is still written as sent.
    - The Claude Code guide names two more Git Bash traps: every argument that starts with `/` is turned into a path, and `sed` and `awk` drop the CR of CRLF files.
3. **0.5.5** (not on crates.io, its changes are part of 0.5.6)
    - `search-file-contents` takes `outputMode`: `files_with_matches` (`rg -l`), `count` (`rg -c`), and `only_matching` (`rg -o`) return paths, line counts, or matched parts instead of whole lines.
    - `search-file-contents` takes `invertMatch` (`rg -v`) for the lines without a match.
    - The reference and the agent guides are checked against the source and the current Claude Code, Codex, Copilot, Gemini CLI, and OpenCode; the reference also names the end of Google's whole-web search on 2027-01-01.
4. **0.5.4**
    - `search-file-contents` heads each file with its path below the searched folder (`./src/main.rs`), and a search in one file has no heading, because the item line already names the folder or file.
    - A failed `search-web` suggests another engine only when one is left to try, and names the engines it could not reach.
    - The README is a short start page; its details are in `docs/reference.md`, `docs/development.md`, and `CHANGELOG.md`.
    - The guides for Codex, GitHub Copilot, Gemini CLI, and OpenCode use the tool names of 0.5.3; copies taken from an earlier version still name tools that are gone.
5. **0.5.3**
    - Every tool has a new name that starts with a verb and says what it acts on. The old names are gone and answer `Unknown tool`, so permission rules, deny lists, hook matchers, and `defer` need the new names:
        1) files: `file-read` → `read-whole-files`, `file-read-line-range` → `read-file-lines`, `file-write` → `write-file`, `file-edit` → `replace-text-block`, `file-edit-lines` → `edit-lines-by-number`, `file-replace` → `replace-pattern-in-files`, `file-diff` → `compare-two-files`;
        2) folders and paths: `dir-create` → `create-folder`, `dir-list` → `show-folder-tree`, `path-copy` → `copy-path`, `path-move` → `move-path`, `path-remove` → `delete-path-permanently`, `path-stat` → `get-path-info`;
        3) search: `fs-search` → `search-file-contents`, `path-find` → `find-paths-by-attributes`;
        4) git: `git-status` → `show-git-status`, `git-diff` → `show-git-diff`, `git-show` → `show-git-revision`, `git-add` → `stage-git-changes`, `git-commit` → `commit-git-staged`, `git-amend` → `amend-git-commit`;
        5) web: `web-search` → `search-web`, `web-fetch` → `fetch-page-text`, `web-extract` → `convert-html-to-text`, `download-to-file` → `download-url-to-file`;
        6) databases and processes: `sqlite-query` → `run-sqlite-sql`, `mysql-query` → `query-mysql-readonly`, `redis-command` → `run-redis-command`, `proc-list` → `list-processes`.
    - Arguments and results are unchanged. The entries below use the new names.
    - In the library crate, the public handler functions follow the new names too, such as `handle_file_edit` → `handle_replace_text_block`.
    - The descriptions of the read, search, write, and folder tree tools ask for everything a step needs in one call, and for searching first instead of listing folders.
6. **0.5.2**
    - Tool descriptions say what a tool replaces, how to batch it, what fails, and which neighbor fits better, and parameters whose names mislead carry a note.
    - `root` names one folder for all relative paths of a call in the read, search, edit, write, and `get-path-info` tools, `replace-pattern-in-files` excepted.
    - `search-file-contents` takes `beforeLines` and `afterLines`, and a cut result says how many of all matching lines it shows; `totalCount` is then the full count, or a lower bound marked by `totalAtLeast: true`.
    - A cut `find-paths-by-attributes` result says how many entries it shows and, where known, how many match.
    - `get-path-info` shows the modification time as local time in its text; the `modified`, `isDirectory`, `isSymlink`, `linkTarget`, and `targetError` fields are gone, so a script that reads them needs an update.
    - More argument slips are repaired: `-A`, `-B`, and `-C`, one string where a list belongs, and `database` for the `path` of `run-sqlite-sql`.
    - `create-folder` and `copy-path` are no longer marked `anthropic/alwaysLoad`.
7. **0.5.1**
    - `fetch-page-text`, `search-web`, and `read-whole-files` with `isUrl` read the text of a PDF through `pdftotext`.
    - Text with NUL bytes in it, such as a damaged log, is searched and read instead of being refused as binary.
    - Git writes to one work tree take turns, and `commit-git-staged` starts fewer git processes.
    - Protocol version `2025-11-25` is supported.
8. **0.5.0**
    - The first version after 0.4.16; [Coming From 0.4.x](#coming-from-04x) lists what it changed for existing calls.

---

## Coming From 0.4.x

1. **Building from source**
    - The build needs Rust 1.98 or newer; version 0.4.16 needed 1.88.
    - The default build compiles BoringSSL, so it needs CMake, an LLVM libclang, and Git, plus NASM on x86_64 Windows; [Build From Source](docs/development.md#build-from-source) has the details.
    - `cargo install rust-fs-mcp --no-default-features` is the light build. It needs none of those tools, only a C compiler, as before.
    - The light build has no Chrome TLS and HTTP/2 emulation, no cookie jar, no `br`, `deflate`, or `zstd` decompression, and no `[web]` `proxy`, `profile`, or `identity_retry`; every tool and every `web-fetch` fallback step stays.
    - The release archives need no build tools.
2. **Arguments**
    - Every call is checked against the tool's schema before anything runs. An unknown key, a wrong type, an unknown option value, or a missing required value is refused with `Nothing ran: ...` instead of being ignored, and one bad item stops the whole batch.
    - Sending a text together with its file (such as `content` with `content_path`), or `tail_lines` with a `start_line` above 1, is an error.
3. **Files and edits**
    - `fs-move` refuses an existing destination unless `force: true` is set; it used to replace the destination silently.
    - `fs-edit-lines` with `after: true` past the last line is an error; it used to append.
    - `fs-write` with `mode: "append"` converts the text to the file's own encoding and line endings, and it is an error when that encoding cannot hold a character or when non-ASCII text goes to a file that is not valid UTF-8, UTF-16, or EUC-KR; it used to add UTF-8 bytes to any file.
    - A write fails when the file changed on disk after the tool read it.
    - `wordMatch` in `fs-replace` and `fs-search` follows `rg -w`, so a pattern that starts or ends with a symbol, such as `--flag` or `@Autowired`, matches too.
    - `fs-replace` with `mode: "ast"` refuses a replacement variable that the pattern does not capture; it used to write empty text there.
    - `fs-diff` refuses text with NUL bytes unless it is UTF-16; it used to refuse only text that it could not decode.
    - `fs-tree` lists links too, as `name@`; it used to leave them out.
4. **Search**
    - An `fs-search` pattern that needs a newline (`\n`) requires `multiline: true`; without it the call is an error, not zero matches.
    - `maxResults` counts matches only, not their context lines, and the kept matches are the first in path order.
    - `maxResults: 0` is an error in `fs-search`; it used to return an empty result.
5. **Git**
    - `paths`, `filesToStage`, and `filePath` are read from the `path` you pass, not from the repository root, and a name that exists only from the root is refused.
    - `git-diff` with `staged: true` takes one revision; two revisions or a range is an error.
    - `git-add` with `paths: []` is an error; it used to stage everything under `path`, which a call without `paths` still does.
    - `git-add`, `git-commit`, and `git-amend` refuse a repository whose `core.worktree` or `GIT_WORK_TREE` points elsewhere.
6. **Web**
    - `web-search` has no `page` option and no `bing` engine; `engine` takes `auto`, `google`, `duckduckgo`, `yandex`, or `seznam`.
    - `web-fetch` returns an error for a binary body other than a PDF and for a page with nothing to read, and `fs-read` with `isUrl` also for a status outside 2xx and a bot challenge; these used to come back as content.
    - A redirect to a login page no longer counts as a success: `web-fetch` starts its fallback steps, and `fetchTop`, `web-download`, and `fs-read` with `isUrl` return an error.
    - When a site refuses it, `web-fetch` asks once more as a second client and then asks the Wayback Machine; `fallback: false` turns every such step off. An installed browser joins these steps only with `browser = true` under `[web]`.
    - `web-download` writes only a complete, non-empty 2xx response that is not a bot challenge or a login page; an error page or an empty download is refused.
    - A public page can no longer redirect a request to loopback.
7. **Databases**
    - `db-mysql` also refuses sequence changes, more replication wait functions, plugin functions that change server state, and control characters outside quoted text.
    - `db-sqlite` refuses values for `PRAGMA`s that change the whole server process.
    - `db-redis` also refuses `SAVE`, `SWAPDB`, `CLIENT PAUSE`, `CLIENT UNPAUSE`, `ACL LOG RESET`, and changes to ACL users.
8. **Protocol and results**
    - A JSON-RPC array gets an array reply only after the client negotiated `2025-03-26`.
    - Successful items of the write tools return one short line, and in lossless mode they carry no `[meta]` fields, so a script that parses those lines needs an update.
    - The text of `os-processes` starts with a count line, such as `200 of 340 processes`, above the header line.
    - `tools/list` leaves out rarely sent keys, such as `args_path` and `content_offset`; calls that send them work as before.
