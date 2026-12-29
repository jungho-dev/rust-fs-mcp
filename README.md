# rust-fs-mcp

## Overview

1. **What it is**
    - A native Rust stdio [MCP](https://modelcontextprotocol.io) server that gives an AI agent one batch-first toolset for local files, search, git, and the web.
    - It speaks JSON-RPC over stdin/stdout and ships as a single self-contained binary.
    - Request shapes follow the public fs-mcp contract; tool names are this server's own verb phrases since 0.5.3.
2. **Supported agents**
    - Only these five MCP hosts are supported: Claude Code, OpenAI Codex, GitHub Copilot (VS Code agent mode and Copilot CLI), Gemini CLI, and OpenCode.
    - Each one has its own routing guide under `docs/<agent>/FS.md`; other MCP clients may connect but are not supported.
3. **Highlights**
    - One binary with no Node, Python, or `rg` runtime; `git` on PATH is needed only for the git tools, the optional `ast-grep` CLI only for `replace-pattern-in-files` `mode: "ast"`, and the optional `pdftotext` and `magick` programs only for PDF and non-web image reads.
    - 26 tools across files, directories, paths, edits, content search, git, the web, and SQLite, plus the Windows-only read-only process list `list-processes` (27 on Windows).
    - An optional read-only `query-mysql-readonly` tool, one more on any OS, is listed only when config.toml has a `[mysql]` section; its MySQL wire client is built in, with no driver crate.
    - `run-sqlite-sql` runs any SQL on a local SQLite file and is always listed; its SQLite engine is bundled (`rusqlite`, compiled from C), so no `sqlite3` program is needed.
    - An optional `run-redis-command` tool, one more on any OS, is listed only when config.toml has a `[redis]` or `[redis.<name>]` section; its RESP2 client is built in, with no Redis client crate.
    - In-process path finding with `fd` semantics, pattern replacement with `sd` semantics, and unified diffs on the `similar` library.
    - Batch-first input: same-kind operations take an `items[]` or `paths[]` array and run on a pooled parallel executor.
    - In-process content search on ripgrep's own libraries (`grep-searcher`, `ignore`).
    - A browser-emulating HTTPS transport (`wreq` with Chrome TLS/HTTP2 profiles, coherent `Sec-Ch-Ua*` client hints, cookie jar, decompression, optional proxy) behind a per-hop SSRF guard, with a tokio-free `ureq` fallback.
    - `fetch-page-text` reads a refused page through fallback steps: a second client identity, then the Wayback Machine, and, with `browser = true` under `[web]`, an installed Chromium-based browser without a window that also opens script-only pages; [Network And Privacy](#network-and-privacy) names every outside service a call can contact.
    - One compact response envelope, size-bounded to stay under an MCP client's output-token cap.
4. **Documents**
    - Korean version: [README-ko.md](README-ko.md)
    - What the latest versions changed: [Recent Changes](#recent-changes)
    - Changes that can break an existing 0.4.x call: [Coming From 0.4.x](#coming-from-04x)
    - Source tree: [ARCHITECTURE.md](ARCHITECTURE.md)
    - Routing guides for agent instruction files: [Claude Code](docs/claude/FS.md), [Codex](docs/codex/FS.md), [GitHub Copilot](docs/copilot/FS.md), [Gemini CLI](docs/gemini/FS.md), [OpenCode](docs/opencode/FS.md)
    - License: [LICENSE.md](LICENSE.md)

---

## Recent Changes

1. **0.5.4**
    - `search-file-contents` heads each file with its path below the searched folder (`./src/main.rs`), and a search in one file has no heading, because the item line already names the folder or file.
    - A failed `search-web` suggests another engine only when one is left to try, and names the engines it could not reach.
2. **0.5.3**
    - Every tool has a new name that starts with a verb and says what it acts on. The old names are gone and answer `Unknown tool`, so permission rules, deny lists, hook matchers, and `defer` need the new names:
        1) files: `file-read` → `read-whole-files`, `file-read-line-range` → `read-file-lines`, `file-write` → `write-file`, `file-edit` → `replace-text-block`, `file-edit-lines` → `edit-lines-by-number`, `file-replace` → `replace-pattern-in-files`, `file-diff` → `compare-two-files`;
        2) folders and paths: `dir-create` → `create-folder`, `dir-list` → `show-folder-tree`, `path-copy` → `copy-path`, `path-move` → `move-path`, `path-remove` → `delete-path-permanently`, `path-stat` → `get-path-info`;
        3) search: `fs-search` → `search-file-contents`, `path-find` → `find-paths-by-attributes`;
        4) git: `git-status` → `show-git-status`, `git-diff` → `show-git-diff`, `git-show` → `show-git-revision`, `git-add` → `stage-git-changes`, `git-commit` → `commit-git-staged`, `git-amend` → `amend-git-commit`;
        5) web: `web-search` → `search-web`, `web-fetch` → `fetch-page-text`, `web-extract` → `convert-html-to-text`, `download-to-file` → `download-url-to-file`;
        6) databases and processes: `sqlite-query` → `run-sqlite-sql`, `mysql-query` → `query-mysql-readonly`, `redis-command` → `run-redis-command`, `proc-list` → `list-processes`.
    - Arguments and results are unchanged. The entries below use the new names.
    - The descriptions of the read, search, write, and folder tree tools ask for everything a step needs in one call, and for searching first instead of listing folders.
3. **0.5.2**
    - Tool descriptions say what a tool replaces, how to batch it, what fails, and which neighbor fits better, and parameters whose names mislead carry a note.
    - `root` names one folder for all relative paths of a call in the read, search, edit, write, and `get-path-info` tools, `replace-pattern-in-files` excepted.
    - `search-file-contents` takes `beforeLines` and `afterLines`, and a cut result says how many of all matching lines it shows; `totalCount` is then the full count, or a lower bound marked by `totalAtLeast: true`.
    - A cut `find-paths-by-attributes` result says how many entries it shows and, where known, how many match.
    - `get-path-info` shows the modification time as local time in its text; the `modified`, `isDirectory`, `isSymlink`, `linkTarget`, and `targetError` fields are gone, so a script that reads them needs an update.
    - More argument slips are repaired: `-A`, `-B`, and `-C`, one string where a list belongs, and `database` for the `path` of `run-sqlite-sql`.
    - `create-folder` and `copy-path` are no longer marked `anthropic/alwaysLoad`.
4. **0.5.1**
    - `fetch-page-text`, `search-web`, and `read-whole-files` with `isUrl` read the text of a PDF through `pdftotext`.
    - Text with NUL bytes in it, such as a damaged log, is searched and read instead of being refused as binary.
    - Git writes to one work tree take turns, and `commit-git-staged` starts fewer git processes.
    - Protocol version `2025-11-25` is supported.
5. **0.5.0**
    - The first version after 0.4.16; [Coming From 0.4.x](#coming-from-04x) lists what it changed for existing calls.

---

## Coming From 0.4.x

1. **Building from source**
    - The build needs Rust 1.98 or newer; version 0.4.16 needed 1.88.
    - The default build compiles BoringSSL, so it needs CMake, an LLVM libclang, and Git, plus NASM on x86_64 Windows; [Build From Source](#build-from-source) has the details.
    - `cargo install rust-fs-mcp --no-default-features` is the light build. It needs none of those tools, only a C compiler, as before.
    - The light build has no Chrome TLS and HTTP/2 emulation, no cookie jar, no `br`, `deflate`, or `zstd` decompression, and no `[web]` `proxy`, `profile`, or `identity_retry`; every tool and every `fetch-page-text` fallback step stays.
    - The release archives need no build tools.
2. **Arguments**
    - Every call is checked against the tool's schema before anything runs. An unknown key, a wrong type, an unknown option value, or a missing required value is refused with `Nothing ran: ...` instead of being ignored, and one bad item stops the whole batch.
    - Sending a text together with its file (such as `content` with `content_path`), or `tail_lines` with a `start_line` above 1, is an error.
3. **Files and edits**
    - `move-path` refuses an existing destination unless `force: true` is set; it used to replace the destination silently.
    - `edit-lines-by-number` with `after: true` past the last line is an error; it used to append.
    - `write-file` with `mode: "append"` converts the text to the file's own encoding and line endings, and it is an error when that encoding cannot hold a character or when non-ASCII text goes to a file that is not valid UTF-8, UTF-16, or EUC-KR; it used to add UTF-8 bytes to any file.
    - A write fails when the file changed on disk after the tool read it.
    - `wordMatch` in `replace-pattern-in-files` and `search-file-contents` follows `rg -w`, so a pattern that starts or ends with a symbol, such as `--flag` or `@Autowired`, matches too.
    - `replace-pattern-in-files` with `mode: "ast"` refuses a replacement variable that the pattern does not capture; it used to write empty text there.
    - `compare-two-files` refuses text with NUL bytes unless it is UTF-16; it used to refuse only text that it could not decode.
    - `show-folder-tree` lists links too, as `name@`; it used to leave them out.
4. **Search**
    - A `search-file-contents` pattern that needs a newline (`\n`) requires `multiline: true`; without it the call is an error, not zero matches.
    - `maxResults` counts matches only, not their context lines, and the kept matches are the first in path order.
    - `maxResults: 0` is an error in `search-file-contents`; it used to return an empty result.
5. **Git**
    - `paths`, `filesToStage`, and `filePath` are read from the `path` you pass, not from the repository root, and a name that exists only from the root is refused.
    - `show-git-diff` with `staged: true` takes one revision; two revisions or a range is an error.
    - `stage-git-changes` with `paths: []` is an error; it used to stage everything under `path`, which a call without `paths` still does.
    - `stage-git-changes`, `commit-git-staged`, and `amend-git-commit` refuse a repository whose `core.worktree` or `GIT_WORK_TREE` points elsewhere.
6. **Web**
    - `search-web` has no `page` option and no `bing` engine; `engine` takes `auto`, `google`, `duckduckgo`, `yandex`, or `seznam`.
    - `fetch-page-text` returns an error for a binary body other than a PDF and for a page with nothing to read, and `read-whole-files` with `isUrl` also for a status outside 2xx and a bot challenge; these used to come back as content.
    - A redirect to a login page no longer counts as a success: `fetch-page-text` starts its fallback steps, and `fetchTop`, `download-url-to-file`, and `read-whole-files` with `isUrl` return an error.
    - When a site refuses it, `fetch-page-text` asks once more as a second client and then asks the Wayback Machine; `fallback: false` turns every such step off. An installed browser joins these steps only with `browser = true` under `[web]`.
    - `download-url-to-file` writes only a complete, non-empty 2xx response that is not a bot challenge or a login page; an error page or an empty download is refused.
    - A public page can no longer redirect a request to loopback.
7. **Databases**
    - `query-mysql-readonly` also refuses sequence changes, more replication wait functions, plugin functions that change server state, and control characters outside quoted text.
    - `run-sqlite-sql` refuses values for `PRAGMA`s that change the whole server process.
    - `run-redis-command` also refuses `SAVE`, `SWAPDB`, `CLIENT PAUSE`, `CLIENT UNPAUSE`, `ACL LOG RESET`, and changes to ACL users.
8. **Protocol and results**
    - A JSON-RPC array gets an array reply only after the client negotiated `2025-03-26`.
    - Successful items of the write tools return one short line, and in lossless mode they carry no `[meta]` fields, so a script that parses those lines needs an update.
    - The text of `list-processes` starts with a count line, such as `200 of 340 processes`, above the header line.
    - `tools/list` leaves out rarely sent keys, such as `args_path` and `content_offset`; calls that send them work as before.

---

## Quick Start

### 1. Download

1. **Release archive**
    - Download the archive for your platform from the [latest release](https://github.com/jungho-dev/rust-fs-mcp/releases/latest).
    - Direct URL pattern: `https://github.com/jungho-dev/rust-fs-mcp/releases/download/<tag>/rust-fs-mcp-<target>.zip`
    - A release can be older than the version on [crates.io](https://crates.io/crates/rust-fs-mcp), so compare its tag first; for a newer version, build from source as item 5 says.
2. **Windows targets**
    - `x86_64-pc-windows-msvc`
    - `aarch64-pc-windows-msvc`
3. **macOS targets**
    - `x86_64-apple-darwin` (Intel)
    - `aarch64-apple-darwin` (Apple Silicon)
4. **Linux targets**
    - `x86_64-unknown-linux-gnu`
    - `aarch64-unknown-linux-gnu`
5. **crates.io**
    - Build from source instead with `cargo install rust-fs-mcp`, which needs Rust 1.98 or newer and the build tools that [Build From Source](#build-from-source) lists; `--no-default-features` builds without most of them.
    - Set `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS` in the environment for that build when you want SQLite math functions such as `sqrt()`; `cargo install` does not read this repository's `.cargo/config.toml`, so without the variable `run-sqlite-sql` has none. The release archives include them.

### 2. Verify

1. **Checksum**
    - Every archive ships with a matching `<archive>.sha256sum` file.
    - Verify the archive before extracting it.

```bash
# macOS and Linux
shasum -a 256 -c rust-fs-mcp-x86_64-unknown-linux-gnu.zip.sha256sum
```

```powershell
# Windows PowerShell: prints True when the hash matches
$zip = ".\rust-fs-mcp-x86_64-pc-windows-msvc.zip"
(Get-FileHash -Algorithm SHA256 $zip).Hash -eq (Get-Content "$zip.sha256sum" -Raw).Split(" ")[0]
```

### 3. Register

1. **Server command**
    - The server takes no arguments; the client only needs the absolute path to the binary.
    - The binary also accepts an internal `--isolated-worker` flag that only the server passes, for its own fancy-regex worker and for the guard that ends an external tool when the server is killed; never put it in a client config.
    - On Windows, point to `rust-fs-mcp.exe` and use forward slashes or escaped backslashes in JSON.
2. **JSON config**
    - Claude Code, Claude Desktop, and most other MCP clients accept this `mcpServers` shape.

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 4. Register With Claude Code

1. **CLI command**
    - `claude mcp add` registers the same server without editing JSON; `--scope user` makes it available in every project.

```bash
claude mcp add --scope user rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

### 5. Check

1. **Restart**
    - Restart the client; the 26 tools appear in `tools/list`, or 27 on Windows with `list-processes`, and one more each with `query-mysql-readonly` when config.toml has a `[mysql]` section with `host` and `user`, and with `run-redis-command` when it has a `[redis]` or `[redis.<name>]` section with `host`.
2. **Protocol and running calls**
    - The server negotiates `2024-11-05`, `2025-03-26`, `2025-06-18`, or `2025-11-25` automatically and offers `2025-11-25` to a client that asks for another version, so the client needs no version setting.
    - `ping` returns an empty result, and `logging/setLevel` accepts the standard MCP log levels.
    - `notifications/cancelled` stops the cancelled call's `search-file-contents` or `find-paths-by-attributes` walk, kills its fancy-regex worker, ends its MySQL, Redis, SQLite, or web call, and sends no response for it.
    - A cancelled call, a timeout, or the end of the server also stops every process an external tool started: `git`, `ast-grep`, `pdftotext`, `magick`, and the browser.
    - A stopped `stage-git-changes` or `commit-git-staged` leaves no lock file behind; a cancelled `commit-git-staged` either changes nothing or leaves a complete commit with an up-to-date index, and a commit that already landed is reported.
    - A file write never stops halfway: a cancelled write tool finishes its write, except a fancy-regex `replace-pattern-in-files` cancelled while planning, which writes nothing, and a cancelled `download-url-to-file`, which leaves the destination as it was.
    - When the client closes stdin, the server gives running calls 1 second, or 0.1 second when the client is Claude Code on Windows, which ends the server 0.3 seconds later; it then cancels the rest and exits, and it waits longer only for calls that are writing files.
    - At most 64 calls run at once and up to 256 more wait, as long as their requests stay within 64 MiB together; a further call gets error `-32000` with `Server busy`.
    - A JSON-RPC array gets an array reply only after the client negotiated `2025-03-26`; any other version, and an invalid message, gets error `-32600`.
    - A request line that cannot be parsed as JSON runs nothing and gets error `-32700`, with the request's own id when that id can still be read.
    - A panic inside a tool ends only that call with error `-32603`, or only that item in a parallel batch, and the server keeps running; what the call changed before that point stays changed, so check it before retrying.
    - A stack overflow or running out of memory still ends the server.
3. **Agent routing**
    - Load the routing guide for your agent from its instruction file so the agent prefers these tools over its built-in ones:
        1) Claude Code: [docs/claude/FS.md](docs/claude/FS.md), imported from `CLAUDE.md`;
        2) Codex: [docs/codex/FS.md](docs/codex/FS.md), pasted into `AGENTS.md`;
        3) GitHub Copilot: [docs/copilot/FS.md](docs/copilot/FS.md), pasted into `.github/copilot-instructions.md` or a `*.instructions.md` file in VS Code, or imported with `@FS.md` in Copilot CLI;
        4) Gemini CLI: [docs/gemini/FS.md](docs/gemini/FS.md), imported from `GEMINI.md`;
        5) OpenCode: [docs/opencode/FS.md](docs/opencode/FS.md), listed in the `instructions` array of `opencode.json`.

---

## Tools

### 1. Catalog

1. **Files and directories**
    - `read-whole-files`, `read-file-lines`, `write-file`, `create-folder`, `show-folder-tree`
2. **Paths and edits**
    - `copy-path`, `move-path`, `delete-path-permanently`, `get-path-info`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`, `compare-two-files`
3. **Search**
    - `search-file-contents`, `find-paths-by-attributes`
4. **Git**
    - `show-git-status`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`, `show-git-diff`, `show-git-revision`
5. **Web**
    - `search-web`, `fetch-page-text`, `convert-html-to-text`, `download-url-to-file`
6. **Database**
    - `query-mysql-readonly`, listed only when config.toml has a `[mysql]` section with `host` and `user`
    - `run-sqlite-sql`, always listed
    - `run-redis-command`, listed only when config.toml has a `[redis]` or `[redis.<name>]` section with `host`
7. **Processes**
    - `list-processes`, listed only on Windows
8. **Annotations**
    - Every tool carries a human-readable `title`, such as `Stage Git Files`, at the top level and in `annotations.title`.
    - `readOnlyHint: true`: `read-whole-files`, `read-file-lines`, `show-folder-tree`, `search-file-contents`, `find-paths-by-attributes`, `get-path-info`, `compare-two-files`, `list-processes`, `show-git-status`, `show-git-diff`, `show-git-revision`, `search-web`, `fetch-page-text`, `convert-html-to-text`
    - `destructiveHint: true`: `write-file`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`, `move-path`, `delete-path-permanently`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`, `download-url-to-file`
    - `destructiveHint: false`: `create-folder`, `copy-path`
    - `stage-git-changes` counts as destructive because `all: true` stages deletions and a path add replaces partially staged hunks.
    - `openWorldHint: true`: `read-whole-files` (for `isUrl` reads), `search-web`, `fetch-page-text`, `download-url-to-file`; every other tool declares `false`.
    - `query-mysql-readonly`, when listed, declares `readOnlyHint: true` and `openWorldHint: false`.
    - `run-sqlite-sql` and `run-redis-command`, when listed, declare `readOnlyHint: false`, `destructiveHint: true`, and `openWorldHint: false`; neither carries `anthropic/alwaysLoad`.
    - `_meta` `anthropic/alwaysLoad: true` marks the tools that a schema-deferring host such as Claude Code exposes from the start instead of behind `ToolSearch`: `read-whole-files`, `read-file-lines`, `write-file`, `show-folder-tree`, `delete-path-permanently`, `get-path-info`, `replace-text-block`, `edit-lines-by-number`, `search-file-contents`, `find-paths-by-attributes`, `compare-two-files`, `show-git-status`, `show-git-diff`, `show-git-revision`, `search-web`, `fetch-page-text`, `convert-html-to-text`, `download-url-to-file`, and `list-processes` on Windows (19 tools on Windows, 18 elsewhere).
    - `defer` under `[tools]` in config.toml takes names out of this set; a deferred tool stays listed and callable.
    - Keys that are almost never sent (`encoding` and `wordMatch` of `search-file-contents`, `fallback` and `maxBytes` of `fetch-page-text`, and others) are left out of the `tools/list` schema but still accepted.

### 2. Files And Directories

1. **read-whole-files**
    - Reads text, binary, image, and directory targets in parallel.
    - `paths[]` reads whole targets; each `items[]` entry takes an optional `offset`/`length` slice, in characters for text; an `offset` past the end is answered with the file's character count.
    - Text with runs of NUL bytes in it, such as a log damaged by a power loss, is read as text when `search-file-contents` would search it: each NUL byte is shown as one space, so `offset` and `startLine` still fit the file, and `nulBytesShownAsSpaces` gives their number in the returned text.
    - `allowMissing: true`, for the whole call or on one `items[]` entry, reports a missing path instead of failing.
    - `isUrl: true` fetches an HTTP/HTTPS URL through the shared web client and returns only a readable text page or the text of a PDF: a status outside 2xx, a bot challenge, a redirect to a login page, another binary, or an empty body is an error, which names `fetch-page-text` or `download-url-to-file` when that tool can help.
    - Images: `png`, `jpg`, `gif`, and `webp` return as image blocks; `avif`, `heic`, `heif`, `bmp`, `tif`, `tiff`, `ico`, and `jxl` are converted to lossless `webp` through `magick`, at most 2000x2000, redone at quality 90 when the lossless result passes 3.5 MB. A `png`, `jpg`, `gif`, or `webp` original over 5 MB is downscaled the same way (`downscaledFrom` reports the original size); without `magick` it goes out unchanged. The first bytes of a file with one of these four names, not the name, decide the type, and a file that only has such a name is read as text or binary.
    - While the images of one call add up to more than 9,000,000 bytes, the largest originals are downscaled the same way, up to 4 at a time.
    - PDF: returns the text from `pdftotext`; `items[].pages` takes `"N"` or `"N-M"` (1-based), each page starts with a `--- page N ---` line, and `pages` on a non-PDF file is an error.
    - A PDF address read with `isUrl: true` gives the same page text and takes `pages`, `offset`, and `length`; download and text extraction share 20 seconds, and without `pdftotext`, or when the PDF holds no text, it is an error that names `download-url-to-file` and the reason.
    - `magick` and `pdftotext` resolve through `RUST_FS_MCP_MAGICK` and `RUST_FS_MCP_PDFTOTEXT` (an absolute path), then absolute `PATH` entries; each runs without a shell with the file path as one argv item, and is stopped after 60 seconds.
2. **read-file-lines**
    - Returns a 1-based line range (`start_line`, optional `line_count`) with line numbers, using native streaming.
    - `tail_lines` returns the last N lines with their real 1-based line numbers, plus `totalLines` and `startLine` (shell `tail -n`); it wins over `line_count`, and combining it with a `start_line` above 1 is an error.
    - A `start_line` past the end returns `[no line N: the file has M lines]`, and an empty file returns `[the file is empty: 0 lines]`.
3. **write-file**
    - Rewrites or appends (`mode`); large content can come from `content_path`.
    - An append takes the file's own encoding and line endings; a character that encoding cannot hold, or non-ASCII text for a file that is not valid UTF-8, UTF-16, or EUC-KR, is an error, and nothing is written.
    - A rewrite writes UTF-8, and when that changes the encoding or the line endings of a text file up to 16 MiB, the reply says so, as in `EUC-KR -> UTF-8, CRLF -> LF`.
    - Calls that write the same file (`write-file`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`) run one at a time, also when they come from different servers or reach the file through different links, so no update is lost; a wait of more than 30 seconds is an error, and `dryRun` previews take no lock.
    - When another program changes the file between the read and the write, the call fails with `the file changed on disk after it was read; nothing was written, retry`.
    - A write replaces the file in one atomic step and keeps its permissions (ACL), attributes, alternate data streams, and creation time. Under heavy disk load on Windows, another program can get "file not found" for some tens of milliseconds during the replacement; the content is not lost, and a second try finds the file.
    - A file with hard links, or one the system does not let be replaced, is written in place so its links stay; if that write fails, the error names the file that holds the complete new content.
    - A killed server can leave a `*.fsmcp.tmp` file behind; a later write in the same folder removes it once it is older than 10 minutes and the original file exists, and `*.kept.fsmcp.tmp` files are never removed. In a folder where the account may not delete, writes work but such files stay.
    - File names work up to the file system limit, 255 characters on NTFS, and `name:stream` writes that alternate data stream in place.
4. **create-folder**
    - Creates one or many directories.
5. **show-folder-tree**
    - Lists directories with `depth`, `maxEntries`, `includeFiles`, `excludePatterns`, and `allowMissing`.
    - Hides `node_modules/`, `target/`, and `.git/` unless the listed path is inside one; `noDefaultExcludes: true` shows them.
    - Links are shown as `name@` and never entered; with `includeFiles: false` only links to folders and broken links are shown.
    - A subfolder that cannot be read is named in a closing `[not listed: ...]` line, and the rest is still listed.
    - An empty listing names the default-hidden folders it left out, as in `[0 entries, but node_modules/ hidden by default (noDefaultExcludes: true)]`.
6. **Legacy encodings**
    - Reads and edits decode UTF-16 (BOM) and EUC-KR/CP949 automatically and write edits back in the original encoding; a character that encoding cannot hold is an error that names the character, and nothing is written.
    - A UTF-16 file without a BOM is decoded too when at least 75% of its NUL bytes sit at the same byte parity and the decoded text has no NUL or control characters.
    - `show-git-diff` and `show-git-revision` decode EUC-KR/CP949 file contents too.
    - The detected encoding is reported as `encoding`.

### 3. Paths And Edits

1. **copy-path, move-path, delete-path-permanently**
    - Copy, move or rename, and delete; a move across volumes copies and then removes the source.
    - `copy-path` and `delete-path-permanently` take `recursive`, required for a directory, and `force`, which lets a copy write over an existing destination and a remove accept an absent path; a copy onto an existing directory merges into it and keeps its other files.
    - `move-path` needs no `recursive` and refuses an existing destination unless `force: true` replaces it, which fails for a non-empty directory; a rename that changes only letter case works without `force`.
    - A move across volumes finishes the whole copy next to the destination before it removes the source, and it refuses a directory that contains links, naming them; read-only files and folders move too and stay read-only.
    - Such a move removes only what it copied, so a file that another program adds to the source meanwhile stays there, and the error says that the source could not be removed completely.
    - Independent paths run in parallel; overlapping paths fall back to a sequential runner.
    - `copy-path` refuses to copy a path onto itself or into its own subtree; links inside a copied directory are skipped, and the result names them and counts them in `skippedLinks`.
    - `delete-path-permanently` on a link removes the link and keeps its target.
    - A recursive removal that fails partway reports `N of M entries were removed, K are left`.
2. **get-path-info**
    - Returns metadata for many paths at once; a link whose target is unreachable is reported with its target and the error.
    - `lines: true` adds `lineCount`, `crlfLines`, `lfLines`, `finalNewline`, and `encoding` (detected from the first 64 KiB) for regular files, like shell `wc -l` and `file`; a file with a NUL in its first 8 KiB reports `binary: true` instead, unless it looks like UTF-16 or is text with runs of NUL bytes, as `search-file-contents` reads it.
    - `hash: "sha256"` adds `sha256` (lowercase hex, binary files included), like shell `sha256sum`.
    - Both options stream the file in 64 KiB chunks.
3. **replace-text-block**
    - Applies exact block replacements (`old_string` → `new_string`).
    - `old_string` must match exactly `expected_replacements` times (default 1); otherwise the edit fails with the matching line numbers and changes nothing.
    - An empty `old_string` is rejected.
    - `replace_all: true` replaces every match when `expected_replacements` is omitted; `expected_replacements` wins when both are set.
    - When `old_string` is not found, the error tells what the file has instead:
        1) `new_string is already present at line N`;
        2) `lines A-B match except for whitespace`;
        3) `closest text is line N`, or `lines A-B`, with the characters that differ;
        4) `ambiguous: N places are equally near`, or `no similar line found`.
    - When one place is clearly meant, the error ends with a ready retry, either `edit-lines-by-number` with its line numbers or the exact text to send as `old_string`.
    - Multi-line `new_string` takes the file's dominant line ending.
4. **edit-lines-by-number**
    - Replaces lines `start_line` to `end_line` (1-based; `end_line` defaults to `start_line`) with `replacement`; an empty `replacement` deletes them, and `after: true` inserts after `end_line` instead, where a line past the end of the file is an error.
    - `expected_lines` rejects the edit when the file's line count differs, unless the value equals the length of the selected range.
    - The new lines take the file's dominant line ending, every other line keeps its own, and a missing final newline stays missing.
5. **dryRun**
    - `replace-text-block` and `edit-lines-by-number` items take `dryRun` (default `false`): every validation and the encode step run, and only the write is skipped.
    - The result is `Would edit ...` plus a unified diff; an identical edit says `No changes`, and a line-ending-only edit says `Only line endings would change` with `eolChanged`.
    - A batch with any `dryRun` item uses the full multi-line output for every item.
6. **replace-pattern-in-files**
    - Runs regex or literal find-and-replace inside files with `sd` semantics, one item per `file_path`; `replacement` is required, and `""` deletes the match.
    - `mode: "regex"` (default) is always multi-line and case-sensitive unless `ignoreCase: true`, not smart-case like `search-file-contents`; `dotAll` and `wordMatch` are optional.
    - Look-around and backreferences switch to fancy-regex; an invalid regex errors with no literal fallback.
    - Each item takes `timeout_ms` (default 25000, at most 86400000); a file may have up to 64 MiB, and its result up to 256 MiB.
    - A fancy-regex item runs in a kill-able worker process that streams match spans back as it finds them, so only the result cap and `maxReplacements` bound it; the worker is killed at the item's `timeout_ms`, and a kill or worker crash fails the item, writes nothing, and leaves the server running.
    - The replacement expands `$1`, `${1}`, `${name}`, and `$$`; an ambiguous `$1a` or `$1_x` and an unknown group reference are rejected; a group that repeats holds its last repetition, in look-around patterns too.
    - Line breaks in the replacement take the file's dominant line ending, always with `mode: "ast"` and in the other modes unless the pattern itself names a line end (`\n`, `\r`, `\R`); a multi-line literal pattern written with LF also matches a CRLF file.
    - A regex with a bare `\n` that finds nothing in a CRLF file gets the hint `write \r?\n for \n`.
    - `mode: "literal"` inserts the replacement verbatim apart from line endings; `mode: "ast"` rewrites by ast-grep pattern and template, keeping the outermost of nested matches like `ast-grep -U`.
    - In `ast` mode, `lang` applies whatever the file extension is; when the file does not parse as `lang`, nothing is written and the error names the line.
    - An `ast` replacement can use only the variables that the pattern captures; any other, and every `$_NAME`, is refused before anything is written, because ast-grep would put empty text there.
    - `maxReplacements` caps the matches in file order (`0` replaces all, like `sd -n`); `expectedReplacements` writes nothing on a count mismatch.
    - Every item is planned in memory before any write, so one failing item writes nothing; same-file items apply in order.
    - Files of 512 KiB or more build each item's unified diff preview from the replacement edit spans instead of a full Myers diff, and fall back to the full diff when spans exceed 250,000 or a shape is unsupported.
    - `dryRun: true` on any item previews the whole call; applied edits return each item's unified diff too.
    - UTF-8 (BOM kept), UTF-16 LE/BE BOM, and EUC-KR/CP949 files are written back in their original encoding.
    - Differences from `sd`:
        1) `wordMatch` keeps the word rule of `rg -w`: `foo|bar` stays word-bounded as a whole, and a pattern that starts or ends with a symbol, such as `--flag`, matches too;
        2) `^` and `$` work on CRLF files;
        3) look-around and backreferences work instead of erroring;
        4) an unknown group reference errors instead of inserting empty text;
        5) backslash escapes such as `\n` in the replacement are kept verbatim, not unescaped.
7. **compare-two-files**
    - Compares `path` with `otherPath`, or with inline `content` or `content_path`, as a git-style unified diff without git.
    - Options: `contextLines` (3), `ignoreWhitespace` (`git diff -b`), and `algorithm` `myers` (default), `patience`, or `histogram`.
    - CRLF and LF are folded before comparing and reported as `eolChanged`; text with NUL bytes is refused unless it is UTF-16, and each side is limited to 64 MiB.
    - Both sides decode UTF-8, UTF-16, and EUC-KR.
    - A long diff is capped near the output budget with `truncated: true` while the insertion and deletion counts stay exact.
8. **ast-grep lookup**
    - The server resolves the `ast-grep` CLI for `replace-pattern-in-files` `mode: "ast"` in this order:
        1) `RUST_FS_MCP_AST_GREP`, absolute or relative to the server's working directory; a `.cmd`, `.bat`, or `.ps1` wrapper resolves to the npm native executable or errors;
        2) on Windows, the server executable's folder, System32, and the Windows folder, in the Rust standard `Command` order;
        3) absolute `PATH` entries, skipping empty and relative ones;
        4) the native executable of an npm `@ast-grep/cli` install next to an `ast-grep.cmd` shim.
    - On Windows every external tool runs in a Job Object and on Unix in its own process group, so a timeout, a cancelled call, or the end of the server also ends its descendants.
    - When the server has a console, as under Claude Code's hidden conhost, the child inherits it; without one the server keeps `CREATE_NO_WINDOW`, about 7 ms more.

### 4. Search

1. **search-file-contents**
    - Runs ripgrep-compatible regex content search in-process and returns the batch result directly.
2. **Flags**
    - `ignoreCase`, `literal` (`rg -F`), `wordMatch` (`rg -w`), `multiline` (`rg -U`), `contextLines`, `beforeLines`, `afterLines`, `includeHidden`, `filePattern`, `excludePatterns`, `maxResults`, `maxColumns`, `respectGitignore`, `noDefaultExcludes`, `encoding`, `timeout_ms`
    - `filePattern` takes globs joined with `|`, such as `*.rs|*.toml`.
    - `excludePatterns` is an array of globs that leave files out; it wins over `filePattern`.
3. **Defaults**
    - Smart-case when `ignoreCase` is omitted.
    - Repository `.gitignore` files are respected; `respectGitignore: false` includes ignored files.
    - `node_modules/` and `target/` are skipped, and `.git/` too under `includeHidden: true`, unless `noDefaultExcludes: true` or the search root is inside one.
    - `contextLines` is 2 and `timeout_ms` is 25000.
    - `beforeLines` and `afterLines` set one side like `rg -B` and `rg -A`; with only one of them the other side is 0 unless `contextLines` is sent too.
    - Lines longer than `maxColumns` (500) are clipped around the match; `0` keeps lines whole, but one longer than half the output budget is still clipped.
4. **Results**
    - Results are sorted by path, and a limit keeps the first matches in that order.
    - `maxResults` (1 or more) counts matches only, and each one keeps its context lines.
    - Collection stops at the response budget with `limitReached: true`.
    - A timeout returns the matches found so far with `timedOut: true`.
    - A missing search path is an error, not zero matches, and the error names the nearest existing folder and the closest names.
    - `totalCount` counts matched lines only, excluding file headings and context lines; when a result is cut it is still the full count, and `totalAtLeast: true` marks a lower bound.
    - The items of a batch share the output budget: small ones stay whole, larger ones are cut, and the note says how many of the matching lines are shown.
    - When something was not searched, one bracketed line above the matches names it and the option that includes it, such as `[0 matches here, but 2 in node_modules (noDefaultExcludes: true)]`; with matches present, hidden and gitignored skips stay silent.
5. **Pattern flavor**
    - Rust regex: a linear-time engine with Unicode-aware `\d \w \b`, so Korean word boundaries work.
    - Look-around and backreferences switch to fancy-regex, bounded by a backtrack limit and run in a kill-able worker process stopped at `timeout_ms` + 1 s; a kill or worker crash fails only that item, and the server keeps running.
    - An invalid regex, including a fancy-regex syntax error, falls back to a literal search once, and the backend label names the error at its position in your pattern.
    - Engine limits, such as an unsupported Unicode-mode change, the recursion depth, or the compiled size, stay errors.
    - `wordMatch` validates the pattern alone before wrapping it, so an unbalanced `)` is a syntax error and `(?x)` comments work.
6. **Other behavior**
    - Binary files are skipped and named; UTF-16 without a BOM is searched, and so is text with NUL bytes in it, such as a log damaged by a power loss, where each run of NUL bytes is read as one space.
    - Large patterns can come from `pattern_path`.
    - `^` and `$` match at line edges in CRLF files as in LF files, so `off$`, `^$`, and `^\s*$` return the same lines for both.
    - A line-by-line search leaves out the CR at a line end unless the pattern names it, so `\r` and `\r$` find the CRLF lines of a file.
    - A pattern that needs `\n` never matches line by line, so it is an error without `multiline: true`; an optional `\n` still searches and adds a note.
    - A multiline pattern with a bare `\n` that finds nothing in CRLF files gets the hint `write \r?\n for \n`.
    - With `multiline: true`, `$` never matches between `\r` and `\n`, so write `\r\n` instead of `\r$`; a search that finds nothing because of it says so.
7. **find-paths-by-attributes**
    - Finds files and directories by name regex or glob with `fd` semantics, without reading contents, on the same `ignore` walk as `search-file-contents`.
    - `pattern` is a smart-case regex, and `glob` is a glob with `|` alternatives; a glob sent as `pattern` is read as a glob when it is not a valid regex or matches nothing as one, and a note says so.
    - Both match the entry name at any depth, directories included; a `glob` with `/` matches the root-relative path instead, then at any depth when that finds nothing. A regex `pattern` that cannot match without `/` is matched on the root-relative path, as with `fullPath: true`.
    - An absolute `glob` works below the search root; one that points outside it is an error.
    - `fullPath: true` matches the root-relative `/` path for both, where `*` stops at `/`, so use `**/*.rs` for any depth.
    - Hidden entries are skipped unless `includeHidden: true` or the pattern or glob starts with `.`.
    - Repository `.gitignore` files are respected like `search-file-contents`; `node_modules/`, `target/`, and `.git/` are skipped unless `noDefaultExcludes: true` or the root is inside one.
8. **find-paths-by-attributes filters**
    - `type` (`any`, `file`, `directory`, `symlink`), `extension` (`rs|toml`), `empty`, `minDepth`/`maxDepth`, `excludePatterns` (`fd --exclude`), and `followLinks`.
    - `size` follows `fd -S`: `+10k` at least, `-1M` at most, `500b` exactly, and `+1k,-1M` for a range. A unit is required, from `b` to `t`, except for 0; `k` is 1000 and `ki` is 1024, and only files match.
    - `changedWithin` and `changedBefore` take a duration (`30m`, `2h`, `7d`, `2w`) or a date (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, RFC 3339, `@epoch`).
    - A date without an offset is local time, like `fd`: a DST overlap takes the later instant, and a gap takes the pre-transition offset.
    - `TZ` is honored as a TZif path, an IANA name, or a POSIX rule; without `TZ` the system zone applies, and on Windows an IANA name needs ICU (Windows 10 1703 or later) or the date errors.
9. **find-paths-by-attributes output**
    - The first line is `<root>:`, then root-relative entries with `/` separators; directories end with `/`.
    - `details: true` appends the size of a file, as in `14 B`, and the UTC RFC 3339 modification time, each after a tab; a directory has only the time.
    - `lines: true` appends a tab and each file's line count, as in `3 lines` (`binary` for a binary file), replacing `find | xargs wc -l`.
    - `sortBy` is `path` (default, component-wise), `modified` (newest first), `size` (largest first), or `lines` (most lines first, implies `lines`); `maxResults` keeps the exact first entries in that order.
    - `limitReached: true` or `timedOut: true` marks partial results; a timeout before the first entry is an error.
    - When nothing matches, a second look of at most 500 ms checks the skipped entries and names the switches that find one, such as `nothing matched as asked, but includeHidden: true finds .env`; when the time runs out, the reply says that not everything was checked.

### 5. Git

1. **Execution**
    - Every git tool requires a `path` and runs the git CLI inside that worktree.
    - `paths`, `filesToStage`, and `filePath` are read from `path` (from its folder when `path` is a file); a name that exists only from the repository root is refused with both readings, and nothing is changed.
    - The toplevel is found on every call by walking ancestor `.git` markers (standard gitdir or `gitdir:` file), without a `git rev-parse` spawn; discovery variables such as `GIT_DIR` and `GIT_WORK_TREE`, bare repos, UNC paths, repository `extensions.*`, a repository owned by another user, and ambiguous shapes are left to `git rev-parse`.
    - A repository whose `core.worktree` or `GIT_WORK_TREE` points elsewhere is read-only here: `show-git-status`, `show-git-diff`, and `show-git-revision` read it and name the folder in `workTree`, while `stage-git-changes`, `commit-git-staged`, and `amend-git-commit` refuse it.
    - `git` is resolved from absolute PATH entries only.
    - Git children run with `GIT_TERMINAL_PROMPT=0`, so git never prompts for credentials on the console.
    - Each git command is stopped after 120 seconds, the hooks of a commit included; no option changes that limit.
    - Calls to one server that change the same work tree (`stage-git-changes`, `commit-git-staged`, `amend-git-commit`) take turns, so parallel calls do not fail on each other's `index.lock`; a call that has waited 30 seconds ends with an error and changes nothing.
    - On Windows a git child inherits the server console when one is attached and gets `CREATE_NO_WINDOW` otherwise.
    - A missing path reports `Path does not exist` with the nearest existing folder and the closest names, a path git does not recognize as a repository reports `Not a git repository`, and any other failure reports `Cannot open the git repository at <path>` with git's own message.
2. **show-git-status**
    - Runs `status --porcelain --branch`; `includeUntracked: false` hides untracked files.
3. **stage-git-changes**
    - Stages paths, with `all`/`update`/`force`; without `paths` it stages everything under `path`, and `paths: []` is refused.
    - An ignored file needs `force: true`, and the error says so.
    - The reply starts with `Files staged: N`; an error after a partial add names the count as `Files staged before this error: N`.
4. **commit-git-staged**
    - Uses the git config identity and fills in `rust-fs-mcp` only for a missing `user.name` or `user.email`, so commits succeed without local git config.
    - `author` (`name` and `email`) overrides the author and the committer.
    - `filesToStage` commits the working-tree content of those files only, untracked ones included; entries that were already staged stay staged, and a refused or failed commit leaves the index as it was.
    - `filesToStage: ["."]` takes every change under `path`, new files included.
    - Supports `amend`, `allowEmpty`, and `noVerify`; the message comes from `message` or a `messagePath` file, whose UTF-8 BOM is dropped. A message of any length works; one too long for a command line reaches git through a temporary file.
    - The message must start with a Conventional Commit header: a type that starts with a lowercase English letter, an optional scope, an optional `!`, and a summary; scope and summary take any language.
    - A commit that landed is reported even when git was cut off afterwards, as `The commit exists, but git did not finish after it`, so check before committing again.
5. **amend-git-commit**
    - Rewrites the last commit: `--no-edit` when no message is given, otherwise a validated new message.
    - Supports `author` or `resetAuthor` (not both), `filesToStage` as in `commit-git-staged`, `allowEmpty`, and `noVerify`.
    - An amend, here or through `commit-git-staged` `amend`, also resets the author date to the current time.
6. **show-git-diff**
    - Runs `git diff` with `staged`, `nameOnly`, `stat`, `source`/`target`, `contextLines`, `check`, and `paths` filters; without `paths` it covers the whole repository.
    - `check` wins over `nameOnly`, `stat`, and `contextLines` in that order.
    - `staged` compares the index with `HEAD` or with one revision given as `source` or `target`; two revisions or a range with `staged` is an error.
    - The output is always git's plain diff; git's color, external diff, and textconv settings do not change it, in `show-git-revision` either.
    - File contents are decoded file by file, as UTF-8 or as EUC-KR/CP949, so one diff can hold both.
    - The diff of an EUC-KR file comes back as UTF-8 text, so convert it to EUC-KR before `git apply`.
7. **show-git-revision**
    - Renders `object` or `objects[]`, not both, through `git show`; without either it shows `HEAD`, and `filePath` shows that file as it was in each one.
    - An object name may contain spaces, such as `HEAD:docs/my file.md`, `:/fix login`, or `HEAD@{2 days ago}`.
    - `stat: true` shows the file summary instead of the patch, and `format: "raw"` prints the raw commit header.
    - File contents are decoded as in `show-git-diff`.
8. **Option guard**
    - Revision inputs that begin with `-` are rejected, so a revision cannot smuggle a git option.

### 6. Web

1. **search-web**
    - Runs one query, `queries[]`, or `items[]` (parallel) and returns numbered title, URL, and snippet hits; `maxResults` default 10, max 20.
    - `engine` is `auto` (default), `google`, `duckduckgo`, `yandex`, or `seznam`; none of them needs an account or a key.
    - `auto` asks Google, DuckDuckGo, Yandex, and Seznam in that order and stops at the first one with hits; Seznam is skipped for a Korean query, because it finds no Korean pages.
    - Google Programmable Search comes first through the `cse.google.com` element endpoint, so the tool works where only Google domains are reachable; DuckDuckGo is its HTML page (form POST), and Yandex and Seznam are read from their public result pages.
    - The header line names the engine that answered and why the earlier ones did not, and the structured `fallbackFrom` carries the same reasons.
    - Google uses public whole-web search-engine ids with a cached `cse_token` (10 minutes), refreshed once when Google rejects it; every engine here is an unofficial route that can change, so the others stay behind it.
    - `fetchTop: N` (max 5) also returns the readability text of the top N hits, `fetchChars` (default 3000) each, fetched in parallel within 10 seconds and 5,000,000 bytes per page; these reads use no fallback step, and a blocked page becomes a one-line `(fetch failed: ...)` note. A PDF among the top hits gives its text too when `pdftotext` is available.
    - `lang` sets the interface language at Google, and `ko` sets the Korean region at DuckDuckGo; default `ko` for a Korean query, else `en`. Yandex and Seznam do not use it.
    - The engine requests of one query share one `timeoutMs` budget (default 15000), and under `auto` the time left is divided evenly among the engines still to ask; `fetchTop` page reads run after it under their own limit.
    - An engine that refuses a request (a challenge, a CAPTCHA, or HTTP 403, 429, or 503) is skipped by `auto` for 5 minutes, and one that cannot be reached, or whose host name does not resolve, is asked last for 1 minute. `auto` also skips Google for 5 minutes after every engine id it had time to ask failed in any other way (another status, an error body, no token, an unreadable answer); an empty result does not count, and neither does a query that every id refuses with HTTP 400. Naming the engine still tries it, and an answer ends the pause.
    - An engine remembered as dropping connections fails at once for 5 minutes (Transport, below), so `auto` goes straight to the next one. When an engine fails under `auto`, the server asks the next one and at the same time tests the connections to the engines after it; an engine that gave no answer there is not dialed again. The later engines that drop connections therefore cost one connection check together, about 3 seconds at the default `timeoutMs` without the name lookup, and a first engine that drops connections costs its own check before that.
2. **fetch-page-text**
    - Fetches one or many URLs over HTTP/HTTPS; a browser starts only in the fallback steps below, and only with `browser = true` under `[web]`.
    - Only a readable page or PDF is a success: a status outside 2xx, another binary, an empty page, and a page that holds only scripts or a refresh are errors that name the next step, such as `save it with download-url-to-file, then open it with read-whole-files`.
    - A PDF returns the text of its pages through `pdftotext` (`--- page N ---` lines) in every `dump` mode, with `offset` and `maxChars` as for a page; without `pdftotext`, or when the PDF holds no text, it is an error that names `download-url-to-file` and the reason. When the time limit ends during the extraction, the error says that the text extraction ran out of time.
    - A redirect from the requested address to a login page is never a plain success: it starts the fallback steps, or is an error when they find nothing or are off. `fetchTop`, `download-url-to-file`, and `read-whole-files` with `isUrl` report it as an error.
    - A nearly empty page that scripts fill and that could not be completed, or a nearly empty page found after a refusal, carries a `[note: ...]` line that names the next step; the structured `note` field carries the same text.
    - `dump` picks the output mode: `markdown` (default), `text`, `links`, `readability` (main content), or raw `html`.
    - Pages long rendered text with `offset`/`maxChars`; an `offset` above 0 continues in the text rendered within the last 5 minutes, and `offset` 0 fetches again.
    - Relative links and redirect targets resolve per RFC 3986: query-only and fragment-only references, dot segments, and `//host` forms; a reference that carries its own scheme, in any letter case and including non-HTTP schemes such as `mailto:`, is kept as written.
    - Links and images in `markdown` output, and the addresses in `links` output, are absolute.
    - Content that a page streams later in `<template for="id">` appears at the element with that `id`, and long text kept in a template inside it is shown too.
    - A page that is valid UTF-8 but declared as Latin-1 is read as UTF-8.
    - A bot challenge (Cloudflare, Vercel, AWS WAF, DataDome, Akamai, DuckDuckGo, a CAPTCHA page, or a generic JavaScript/cookie check) is named in the error instead of being returned as content, including a challenge page served with HTTP 200.
3. **fetch-page-text fallback**
    - With `fallback` (default `true`), a bot challenge, a redirect to a login page, HTTP 403, 429, or 503, or an endless redirect starts these steps; a host that cannot be reached or a timeout does not. The first readable page wins, and one with fewer than 200 visible characters is used only when no step finds more:
        1) a second client identity: the same URL is asked again with a Safari User-Agent, following up to 4 script or cookie-check moves on the same host; with `browser = true`, a page's own JavaScript check is computed in an installed browser that gets no network access;
        2) an installed browser, off by default: with `browser = true` under `[web]`, the page opens headless with an empty profile;
        3) the Wayback Machine: the newest snapshot with HTTP 200, which can be outdated; it is asked at once when the browser is off or fails, or 6 seconds after step 2 began.
    - Reddit and other sites that answer with a JavaScript check need `browser = true`; [Configuration](#4-configuration) shows the setting.
    - The browser step uses Chrome, Chromium, Brave, or Vivaldi as registered on Windows, never Edge, and `google-chrome`, `chromium`, `chromium-browser`, or `brave-browser` from `PATH` elsewhere.
    - At most 4 browsers run at once; downloads are denied, a loopback filter applies the SSRF guard to every address the page loads, and when the call ends, times out, or is cancelled the browser stops and its profile is deleted.
    - The browser does not start after a CAPTCHA, with less than 3 seconds left, or while `[web] proxy` is set, because it would bypass the proxy.
    - No step solves a CAPTCHA or uses your logins or cookies from your own browser.
    - A 2xx page without readable text, such as one that scripts draw, is completed by following its script moves on the same host or, with `browser = true`, by opening it in the browser; `dump: "html"` returns the original instead.
    - A fallback result names its source in the header line and in the structured `via`, `sourceUrl`, `originStatus`, and `originBlockedBy` fields; its structured `status` is that of the returned page, not the origin's.
    - The origin request and the fallback requests share one `timeoutMs` budget.
    - A host that resolves to loopback skips every fallback step.
    - The fallback drops the URL fragment. A refused URL with userinfo or a token-like query key (`token`, `signature`, `session`, `code`, `key`, `X-Amz-*`, and similar names) is not sent to archive.org, while the second identity and the browser still ask its own site; ordinary queries such as `?id=5` still go to archive.org. [Network And Privacy](#network-and-privacy) names the secrets this check misses.
    - The server remembers for 5 minutes, in memory, which step worked for each host and which pages were refused. Every new fetch still asks the page's own address first; the memory only changes the steps after a new refusal:
        1) the step that worked last for the host goes first;
        2) for a page that every step refused before, the Wayback Machine goes before the other steps, and when it had no copy either, the call fails without asking them again;
        3) once two pages of a host were refused, with no readable answer in between and no step remembered as working, the Wayback Machine goes first for every page of that host.
    - A readable answer, direct or through a step, clears the refusals of its host, and the `timeoutMs` named in the error tries every step again.
    - When every step fails, the error lists each reason under `Fallback tried:`; `fallback: false` turns all steps off and returns only the origin error.
4. **convert-html-to-text**
    - Converts HTML you already hold (inline `html` or a local file `path`, not both) into `dump` markdown, text, links, or readability, fully offline; relative links become absolute with `baseUrl` or an absolute `<base href>` in the page, and stay as written without either.
    - Decodes the file by its BOM, its declared charset, or detection (UTF-16, EUC-KR/CP949); a PDF, another binary, or an empty input is an error.
    - HTML nested deeper than 256 levels is flattened at that depth; the same parser serves `fetch-page-text`.
5. **download-url-to-file**
    - Downloads one or many URLs, streamed to a temp file and renamed into place only after a complete, non-empty 2xx response that is not a bot challenge or a login page.
    - `overwrite: true` replaces an existing file through that rename without deleting it first, so any failure leaves the original in place and ends with `nothing was written to <path>`.
    - A killed server can leave a `.download-*.tmp` file behind; a later download into the same folder removes such files once they are older than 10 minutes. A `rust-fs-mcp-pdf-*.pdf` file left in the system temporary folder is removed the same way by a later PDF read.
    - Items that share a destination in one batch run in order instead of in parallel; without `overwrite` the later item fails with `File already exists`.
6. **Transport and identity**
    - The default transport is `wreq` (Cargo feature `web-wreq`), which imitates the TLS and HTTP/2 behavior of Chrome. `transport = "ureq"` under `[web]`, or a build with `--no-default-features`, uses the plain `ureq` client with a fixed, older Chrome header set; [Configuration](#4-configuration) lists every `[web]` key.
    - `wreq` sends the headers of the Chrome version set by `[web] profile` on Windows, `Sec-Ch-Ua*` client hints included.
    - A custom `userAgent` of Chrome 148 or 149, or of Safari 26 on a Mac, gets the headers and the TLS behavior of that browser. Any other one, Edge and Opera included, keeps the profile's headers without the three `Sec-Ch-Ua*` client hints, and one with a line break or NUL inside fails with `Invalid User-Agent header value`.
    - `wreq` keeps the cookies of responses in memory for later requests and decompresses `gzip`, `br`, `deflate`, and `zstd`; `ureq` keeps no cookies and decompresses `gzip` only.
    - Neither transport reads proxy environment variables.
    - One `timeoutMs` deadline covers the whole redirect chain and any identity retry; the SSRF check and pinned DNS repeat on every redirect hop.
    - A direct request first opens a TCP connection to the host: up to 6 of its addresses, IPv4 and IPv6 mixed, are tried 0.15 seconds apart, each for up to 2.5 seconds (a `timeoutMs` above 20000 raises this to one eighth of it, at most 10 seconds), and the request goes to the first one that answers. That address is used again for 1 minute without a new check, unless a request to it ends without a response or takes 1.9 seconds or longer, or the local network address changes; when it no longer accepts a connection, the same request tries the host's other addresses.
    - When no address answers, the call ends with `connect timed out (host unreachable from this network)` instead of waiting out `timeoutMs`, and the message names the connection limit above. The server then checks in the background: once another public host answers, it dials every address of the failed host again, and only after a second full timeout do the same host and port fail at once for 5 minutes. A refused port, a TLS error, and an HTTP error are not remembered.
    - A network outage, or a failure before this server process connected to any other public host, is therefore not remembered. The memory stops counting when DNS returns another address or the local network address changes, and a `timeoutMs` above the default of `fetch-page-text`, `search-web` (its `fetchTop` pages included), or `download-url-to-file` dials again in spite of it; `read-whole-files` with `isUrl` takes no `timeoutMs`, so read such a host with `fetch-page-text`. Loopback targets and requests through `[web] proxy` skip this step.
    - `maxBytes` counts the decompressed bytes while they arrive, and a body that passes it is an error at that moment.
    - `[web] proxy` sends the requests of `wreq` through a proxy, except those to `localhost`, `127.0.0.1`, and `::1`; a malformed proxy URL fails the request, and the error hides its credentials.
    - With `[web] identity_retry` (default `true`), `wreq` answers a bare HTTP 403, one without a bot challenge, by asking once more as the other Chrome version within the same deadline. A custom `userAgent`, a search by form POST, and `download-url-to-file` get no such retry, and when the retry itself fails, the first response counts.
7. **SSRF guard**
    - URLs must be RFC 3986 percent-encoded: raw spaces and control characters are rejected with `Invalid URL` (use `%20` for a space).
    - `search-web`, `fetch-page-text`, `download-url-to-file`, and `read-whole-files` with `isUrl` resolve the host and reject non-public addresses: private, link-local, unique-local, CGNAT, multicast/reserved, and embedded-IPv4 IPv6 forms.
    - The check repeats on every redirect hop.
    - Loopback (`localhost`, `127.0.0.0/8`, `::1`) is allowed for local development; a redirect to loopback is followed only when the requested URL is itself loopback.
    - Validated addresses are pinned into the connection resolver, so a DNS answer that changes between check and connect cannot redirect the request.
    - With a `[web] proxy`, the proxy resolves the target, so DNS pinning applies only to direct connections; private targets are still rejected locally.
8. **Retry**
    - `fetch-page-text`, `download-url-to-file`, and `read-whole-files` with `isUrl` retry a connection reset that arrives before any response byte once, because these GET requests are idempotent; a second reset is reported as an error.
9. **Body size**
    - `fetch-page-text` defaults to 20,000,000 bytes.
    - `download-url-to-file` defaults to the 200,000,000-byte hard ceiling.
    - An explicit `maxBytes` can move either value up to that ceiling.

### 7. Database

1. **query-mysql-readonly**
    - Runs one read-only SQL statement per call against the MySQL server set in the `[mysql]` section of config.toml.
    - `tools/list` includes it only when that section has `host` and `user`; a call without the section returns an error that tells how to enable it.
    - Allowed statements: `SELECT`, `SHOW`, `DESCRIBE`/`DESC`, `EXPLAIN`, and `WITH ... SELECT`.
    - Read the schema first (`SHOW`, `DESCRIBE`, `information_schema` filtered by `TABLE_SCHEMA` and `TABLE_NAME`) and keep every `SELECT` small with `LIMIT`.
2. **Read-only gate**
    - The gate rejects a statement before it reaches the server:
        1) more than one statement in a call;
        2) executable comments (`/*! ... */`, `/*M! ... */`);
        3) optimizer hints that change session variables or the time limit (`SET_VAR`, `MAX_EXECUTION_TIME`);
        4) `INSERT`, `UPDATE`, `DELETE`, or `REPLACE` behind `WITH`;
        5) locking reads (`FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE`);
        6) functions that wait, take or release locks, or reach files, such as `SLEEP`, `BENCHMARK`, `GET_LOCK`, `RELEASE_LOCK`, `MASTER_GTID_WAIT`, and `LOAD_FILE`, with the name in backticks too; `IS_FREE_LOCK` and `IS_USED_LOCK` only read a lock's state and stay allowed;
        7) sequence changes (`NEXTVAL`, `SETVAL`, `NEXT VALUE FOR`) and plugin functions that change server state, such as those of group replication, version tokens, firewall, audit log, and keyring;
        8) control characters outside quoted text, tabs and line breaks excepted;
        9) `EXPLAIN ANALYZE`;
        10) `INTO OUTFILE` and `INTO DUMPFILE`.
    - Keywords inside quoted text and backtick identifiers do not count, so `SELECT 'FOR UPDATE'` passes.
    - The gate does not recognize the Oracle-style `seq.NEXTVAL` of MariaDB with `sql_mode=ORACLE`; the read-only transaction below stops it.
3. **Execution**
    - Every statement runs inside `START TRANSACTION READ ONLY` ... `ROLLBACK`, on a connection that never negotiates multi-statement support.
    - One deadline covers the wait for the previous query, the connect, and the statement.
    - The session carries a server-side time limit just below that deadline: `MAX_EXECUTION_TIME` on MySQL, with `max_statement_time` as the MariaDB fallback.
    - A timeout or a cancel drops the connection and sends `KILL QUERY` from a second connection.
    - Calls are serialized on one connection per server process; an idle connection is reused for 60 seconds and then closed.
    - A connection that timed out, broke, or returned a truncated result is closed instead of reused.
4. **Arguments**
    - `sql`: the statement; `sql_path` reads it from a UTF-8 file instead.
    - `maxRows`: row cap for the call, never above `mysql.max_rows`.
    - `timeout_ms`: time limit for the call, never above `mysql.query_timeout_ms`.
5. **Results**
    - Rows return as a JSON array with one object per line, keys in `SELECT` order; a repeated column name gets a `_2`, `_3` suffix.
    - Integers and floats are JSON numbers; `DECIMAL` and temporal values stay strings so no digit is lost.
    - JSON columns are embedded as JSON, `NULL` is `null`, and binary values that are not printable UTF-8 become `0x` hex, shown up to 256 bytes.
    - A result cut at `maxRows`, at half the output budget in cell values, or at the output budget with column names counted ends after a whole row and reports `truncated: true`; the metadata also carries `rowCount` (the rows shown), `columnCount`, and `queryMs`.
    - A single row larger than the output budget is cut inside the row and also reports `truncated: true`; select fewer columns or use `SUBSTRING`.
6. **Wire client**
    - The client is built in, with no driver crate: plain TCP without TLS, and the text protocol (`COM_QUERY`).
    - Authentication supports `mysql_native_password` and `caching_sha2_password`, both the fast path and RSA full authentication.
7. **Security limits**
    - The connection has no TLS, so statements and rows cross the network unencrypted; use it only on a trusted network.
    - The gate is defense in depth, not the boundary: give the tool a database account that is itself read-only.

### 8. SQLite

1. **run-sqlite-sql**
    - Runs SQL on a local SQLite database file, or on `:memory:`; it is always listed and needs no config.toml section.
    - Any statement works: `SELECT`, `INSERT`, `UPDATE`, `DELETE`, DDL, `PRAGMA`, `ATTACH`, `VACUUM`, and multi-statement scripts, which run in order and stop at the first error.
    - Extension loading and `sqlite3` shell dot-commands (`.tables`, `.schema`, `.dump`) are unavailable; read the schema through `sqlite_schema` and `PRAGMA`.
    - `PRAGMA`s that would change the whole server process (`hard_heap_limit`, `soft_heap_limit`, `temp_store_directory`, `data_store_directory`) take no value.
    - `foreign_keys` is ON.
2. **Engine**
    - rusqlite 0.44.0 with the bundled SQLite, compiled from C at build time (module `src/tools/sqlite/`).
    - `.cargo/config.toml` sets the C compiler and archiver for the Windows gnullvm target and `LIBSQLITE3_FLAGS = "SQLITE_ENABLE_MATH_FUNCTIONS"`.
    - Math functions such as `sqrt()` exist only when that variable was set for the build, as in the release archives; `cargo install` needs it in the environment.
3. **Arguments**
    - `path`: required; a database file path or `:memory:`; `file:` URIs are rejected, and a directory is an error.
    - `sql`: the script; `sql_path` reads it from a UTF-8 file instead.
    - `params`: values for `?` and `?NNN` placeholders by position; `namedParams`: values for `:name`, `@name`, and `$name`, keyed with or without the prefix; a value is null, boolean (1 or 0), integer, number, or string, and giving both is an error.
    - `readOnly` (default `false`): opens the file read-only, so SQLite refuses every write to it; `VACUUM` (including `VACUUM INTO`) is refused too, while TEMP tables and query-form `PRAGMA`s still work.
    - `create` (default `false`): a missing file is an error unless `create: true`, and its parent directory must exist; `create` together with `readOnly` is an error.
    - `transaction` (default `false`): wraps the script in `BEGIN IMMEDIATE` (`BEGIN` with `readOnly`) and `COMMIT`; any error rolls everything back.
    - `maxRows`: row cap across all statements, default 1000, at most 10000.
    - `timeout_ms`: time limit for the call from opening the file to `COMMIT`, lock waits included, default 30000, at most 600000; the running statement or lock wait ends past it or on cancel, and `PRAGMA busy_timeout` can only shorten a lock wait.
4. **Transactions**
    - Each call opens and closes its own connection, so `BEGIN` and `COMMIT` must sit in one call; a transaction left open is rolled back and the call returns an error.
    - Without `transaction: true`, statements before a failing one stay committed.
5. **Results**
    - Rows return as a JSON array with one object per line, keys in column order; a repeated column name gets a `_2`, `_3` suffix.
    - `INTEGER` and `REAL` are JSON numbers and `TEXT` is a string; a `BLOB` or non-UTF-8 `TEXT` becomes `0x` hex, shown up to 256 bytes.
    - A multi-statement call puts `-- statement N` above each row-returning statement's array and ends with `OK (N statement(s), M row(s) affected)`; a single statement that returns no rows reports `OK (M row(s) affected)`.
    - A syntax or name error shows its line, its column, and the text around it, not the whole script.
    - A write with `RETURNING` runs to its end even when its rows are cut.
    - A result cut at `maxRows`, at half the output budget, or inside a single row at the output budget reports `truncated: true`; the metadata also carries `statementCount`, `rowCount`, `columnCount`, `changes`, `lastInsertRowid`, `readOnly`, and `queryMs`.
    - A single row larger than the output budget is cut inside the row; select fewer columns or use `substr`.
6. **Safety**
    - There is no statement gate: writes, deletes, and DDL apply at once, and `readOnly: true` is the only read-only switch.
    - A busy or locked database errors with a hint to retry, raise `timeout_ms`, or use `readOnly: true`; a call that already has `readOnly: true` gets only the first two.

### 9. Redis

1. **run-redis-command**
    - Runs Redis commands on a target set in the `[redis]` or `[redis.<name>]` sections of config.toml; `tools/list` includes it only when at least one target has a `host`, and a call without a target returns an error that tells how to enable it.
    - Only configured addresses are reachable: the call names a target, never a host or port, and an unknown target errors with the configured names.
    - Reads, writes, deletes, `MULTI ... EXEC`, and admin reads run in order on one connection; commands are argv arrays such as `[["HGETALL","user:1"],["DEL","tmp:1"]]`.
    - Target keys and defaults are in Configuration.
2. **Arguments**
    - `target`: the target name (`[redis]` is `default`, `[redis.<name>]` is `<name>`); optional when exactly one target is configured.
    - `commands`: 1 to 100 argv arrays of strings, run in order; write a number as a string, such as `"60"`.
    - `db`: logical database for the call, default the target's `db`.
    - `scanAll`: repeats `SCAN`, `SSCAN`, `HSCAN`, and `ZSCAN` until the cursor returns to 0 or `maxItems` is reached.
    - `maxItems`: item cap per reply, never above the target's `max_items`; `scanAll` needs 2 or more.
    - `timeout_ms`: time limit for the whole call, never above the target's `command_timeout_ms`.
3. **Gate**
    - Every command of the call is checked before anything is sent; one rejection rejects the call:
        1) commands that make the server reach other addresses or change or stall the server itself: `MIGRATE`, `REPLICAOF`, `SLAVEOF`, `FAILOVER`, `SYNC`, `PSYNC`, `REPLCONF`, `SHUTDOWN`, `DEBUG`, `SAVE`, `SWAPDB`, `CLIENT PAUSE`/`UNPAUSE`, `CONFIG` except `GET`/`HELP`/`RESETSTAT`, `MODULE` except `LIST`/`HELP`, `ACL` except reads such as `LIST`, `GETUSER`, and `LOG` without `RESET`, and `CLUSTER` and `SENTINEL` subcommands other than reads;
        2) streaming: `SUBSCRIBE` and its variants, `MONITOR` (`PUBLISH` and `PUBSUB` work);
        3) connection state: `SELECT` (pass `db` instead), `AUTH`, `HELLO`, `RESET`, `QUIT`, `CLIENT REPLY`, `CLIENT TRACKING`;
        4) Lua scripting: `EVAL`, `EVALSHA`, `EVAL_RO`, `EVALSHA_RO`, `FCALL`, `FCALL_RO`, `FUNCTION LOAD`, `FUNCTION RESTORE`;
        5) blocking waits (`BLPOP`, `XREAD BLOCK`, `WAIT`, and similar) outside 1 ms to `timeout_ms` minus 500 ms, and a `MULTI` that is nested or has no `EXEC` or `DISCARD` in the same call.
    - Data commands such as `FLUSHDB` and `KEYS` pass the gate.
4. **Execution**
    - Calls are serialized; one idle connection per target is kept for 60 seconds and gets a `PING` before reuse, with one reconnect, and a user command is never retried.
    - A connection that hit an I/O, protocol, or timeout failure, a cancel, or `MULTI` or `WATCH` is closed instead of reused.
    - Waiting for a reply ends at the call deadline or on cancel.
    - Cluster redirects (`MOVED`, `ASK`) are returned, never followed.
5. **Results**
    - One JSON line per command: `{"cmd":...,"reply":...}`, or `{"cmd":...,"error":...}` for an error reply.
    - A status reply is a string, an integer a number, nil `null`, and an array an array; bulk text is a string when it is UTF-8, otherwise `{"base64":...}`.
    - With `scanAll`, a scan line carries `{"cursor":...,"items":[...]}` as its reply.
    - When `scanAll` stops early, a call with the returned `cursor` continues the scan, and an item may appear twice; entries are skipped only when the line carries a `note`.
    - A first page that is cut is read again with a smaller `COUNT`. A page still cut at `COUNT 1`, such as a small hash that Redis returns in one page, loses its rest: the `note` says how many entries are missing or cut, at which cursor, and what helps, such as a higher `maxItems`, `HGET`, `ZRANGE`, or a narrower `MATCH`.
    - A scan that could read nothing, for example because earlier replies of the call used up the output budget, returns `{"cmd":...,"error":"nothing was read: ..."}` instead of a cursor. It counts in `errorCount`, and later commands still run.
    - An error reply outside a transaction stops the batch with `[stopped: command N returned an error; M later command(s) were not sent]`.
    - A reply cut at `maxItems`, at half the output budget, or at the output budget reports `truncated: true`; the metadata carries `target`, `db`, `commandCount`, `executed`, `errorCount`, `truncated`, and `elapsedMs`.
6. **Security limits**
    - The connection is plain TCP without TLS, so commands and replies cross the network unencrypted; use it only on a trusted network.
    - There is no read-only mode: writes and deletes apply at once, so read before you change.
    - Give the tool a Redis account (`user`) that itself holds only the rights it needs.

### 10. Processes

1. **list-processes**
    - Lists running processes on Windows only; `tools/list` includes it only there, and a call elsewhere returns an error.
    - It reads the process table inside the server through `wtsapi32`, so no child process starts.
    - `name`: a case-insensitive glob on the image name (`*` and `?`); a pattern without a dot also matches the name without `.exe`, and an empty `name` is no filter.
    - `pids`: exact PIDs, combined with `name` by AND.
    - `maxResults`: 1 to 2000, default 200.
2. **Output**
    - The first line is `N of M processes`: N rows are listed and M processes match. When rows are cut, the same line names the limit that did it and the way around it.
    - A `PID\tNAME\tMEM_KB\tSESSION` header line follows, then one line per process; a session without a name is shown as `id N`.
    - No match is not an error: the result is the header line and `0 processes`, and for a `name` without `*` or `?` that line also lists up to five running names that contain it.
    - The structured result carries `count`, `truncated`, and `processes`; in lossless mode the rows are sent once, as text, and `[meta]` carries `count`, and `truncated` when rows were cut.

### 11. Parameters

1. **Notation**
    - Each line lists every parameter in a tool's input schema: call-level ones first, then the fields of one `items[]` entry.
    - Parentheses mark a required parameter or hold the default; a boolean without one is off, except `ignoreCase` of `search-file-contents` and `find-paths-by-attributes`, where omitting it means smart-case.
    - Every tool also takes `args_path`, `args_offset` (0), and `args_length`, as Large Arguments describes.
    - `tools/list` leaves these accepted keys out to stay short:
        1) `args_path`, `args_offset`, `args_length`, and every `_offset`, `_length`, `messageOffset`, and `messageLength` key that slices a file;
        2) in an entry: `isUrl` and `allowMissing` of `read-whole-files`, `allowMissing` of `read-file-lines`, `encoding`, `pattern_path`, `timeout_ms`, and `wordMatch` of `search-file-contents`, `empty`, `minDepth`, and `timeout_ms` of `find-paths-by-attributes`, `engine`, `lang`, `fetchTop`, `fetchChars`, and `timeoutMs` of `search-web`, `timeoutMs`, `maxBytes`, `userAgent`, and `fallback` of `fetch-page-text`, and `maxBytes` and `timeoutMs` of `download-url-to-file`;
        3) at call level: `root` of `search-file-contents`, `find-paths-by-attributes`, `get-path-info`, `write-file`, and `edit-lines-by-number`, `items`, `query`, `lang`, and `timeoutMs` of `search-web`, and `fallback`, `maxBytes`, `maxRedirects`, `timeoutMs`, and `userAgent` of `fetch-page-text`.
    - Where a tool takes both `paths` and `items`, one of them is enough, and a call that sends both handles all of them.
2. **Files and directories**
    - `read-whole-files`: `root`, `paths`, `allowMissing`, `items`; entry: `path` (required), `isUrl`, `offset` (0), `length`, `pages`, `allowMissing`
    - `read-file-lines`: `root`, `paths`, `allowMissing`, `items`; entry: `path` (required), `start_line` (1), `line_count`, `tail_lines`, `allowMissing`
    - `write-file`: `root`, `items`; entry: `path` (required), `content`, `content_path`, `content_offset` (0), `content_length`, `mode` (rewrite)
    - `create-folder`: `paths`
    - `show-folder-tree`: `allowMissing`, `items`; entry: `path` (required), `depth` (2), `maxEntries`, `excludePatterns`, `includeFiles` (true), `noDefaultExcludes`
3. **Paths**
    - `copy-path`: `items`; entry: `source` (required), `destination` (required), `recursive`, `force`
    - `move-path`: `items`; entry: `source` (required), `destination` (required), `force`
    - `delete-path-permanently`: `paths`, `recursive`, `force`, `items`; entry: `path` (required), `recursive`, `force`
    - `get-path-info`: `root`, `paths`, `allowMissing`, `lines`, `hash`
4. **Edits**
    - `replace-text-block`: `root`, `items`; entry: `file_path` (required), `old_string`, `old_string_path`, `old_string_offset` (0), `old_string_length`, `new_string`, `new_string_path`, `new_string_offset` (0), `new_string_length`, `expected_replacements` (1), `replace_all`, `dryRun`
    - `edit-lines-by-number`: `root`, `items`; entry: `file_path` (required), `start_line` (required), `end_line`, `replacement`, `replacement_path`, `replacement_offset` (0), `replacement_length`, `after`, `expected_lines`, `dryRun`
    - `replace-pattern-in-files`: `items`; entry: `file_path` (required), `pattern`, `pattern_path`, `pattern_offset` (0), `pattern_length`, `replacement`, `replacement_path`, `replacement_offset` (0), `replacement_length`, `mode` (regex), `ignoreCase`, `dotAll`, `wordMatch`, `maxReplacements` (0), `expectedReplacements`, `lang`, `timeout_ms` (25000), `dryRun`
    - `compare-two-files`: `items`; entry: `path` (required), `otherPath`, `content`, `content_path`, `content_offset` (0), `content_length`, `contextLines` (3, at most 10000), `ignoreWhitespace`, `algorithm` (myers)
5. **Search**
    - `search-file-contents`: `root`, `items`; entry: `path` (required), `pattern`, `pattern_path`, `pattern_offset` (0), `pattern_length`, `filePattern`, `excludePatterns`, `ignoreCase`, `literal`, `wordMatch`, `multiline`, `contextLines` (2), `beforeLines`, `afterLines`, `maxResults`, `maxColumns` (500), `includeHidden`, `respectGitignore` (true), `noDefaultExcludes`, `encoding`, `timeout_ms` (25000)
    - `find-paths-by-attributes`: `root`, `items`; entry: `path` (required), `pattern`, `glob`, `fullPath`, `ignoreCase`, `type` (any), `extension`, `size`, `changedWithin`, `changedBefore`, `empty`, `minDepth`, `maxDepth`, `includeHidden`, `respectGitignore` (true), `noDefaultExcludes`, `excludePatterns`, `followLinks`, `sortBy` (path), `lines`, `details`, `maxResults`, `timeout_ms` (25000)
6. **Git**
    - `show-git-status`: `path` (required), `includeUntracked` (true)
    - `stage-git-changes`: `path` (required), `paths`, `all`, `update`, `force`
    - `commit-git-staged`: `path` (required), `message`, `messagePath`, `messageOffset` (0), `messageLength`, `author` with `name` and `email`, `amend`, `allowEmpty`, `noVerify`, `filesToStage`
    - `amend-git-commit`: `path` (required), `message`, `messagePath`, `messageOffset` (0), `messageLength`, `author` with `name` and `email`, `resetAuthor`, `allowEmpty`, `noVerify`, `filesToStage`
    - `show-git-diff`: `path` (required), `source`, `target`, `paths`, `staged`, `nameOnly`, `stat`, `check`, `contextLines`
    - `show-git-revision`: `path` (required), `object`, `objects`, `filePath`, `format`, `stat`
7. **Web**
    - `search-web`: `query`, `queries`, `maxResults` (10), `engine` (auto), `lang`, `fetchTop` (0), `fetchChars` (3000), `timeoutMs` (15000), `items`; entry: `query` (required), `maxResults`, `engine`, `lang`, `fetchTop`, `fetchChars`, `timeoutMs`
    - `fetch-page-text`: `url`, `dump` (markdown), `timeoutMs` (20000), `maxBytes` (20000000), `maxRedirects` (5), `userAgent`, `offset` (0), `maxChars`, `fallback` (true), `items`; entry: `url` (required), `dump`, `timeoutMs`, `maxBytes`, `userAgent`, `offset`, `maxChars`, `fallback`
    - `convert-html-to-text`: `items`; entry: `html`, `path`, `dump` (markdown), `baseUrl`
    - `download-url-to-file`: `maxBytes` (200000000), `timeoutMs` (20000), `maxRedirects` (5), `userAgent`, `items`; entry: `url` (required), `path` (required), `maxBytes`, `timeoutMs`, `overwrite`
8. **Databases and processes**
    - `query-mysql-readonly`: `sql`, `sql_path`, `maxRows`, `timeout_ms`
    - `run-sqlite-sql`: `path` (required), `sql`, `sql_path`, `params`, `namedParams`, `readOnly`, `create`, `transaction`, `maxRows` (1000), `timeout_ms` (30000)
    - `run-redis-command`: `commands` (required), `target`, `db`, `scanAll`, `maxItems`, `timeout_ms`
    - `list-processes`: `name`, `pids`, `maxResults` (200)

---

## Usage

### 1. Batch Input

1. **One call per kind**
    - Pass every same-kind target in one call.
    - Keep read batches near 3-8 files and split larger sets.
    - An oversized item is truncated on its own; the call is never rejected.
    - The one exception is a response line over 15 MiB, such as many large images: an error that asks for fewer or smaller items replaces it.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read-whole-files","arguments":{"paths":["src/main.rs","src/lib.rs","Cargo.toml"]}}}
```

### 2. Argument Check

1. **Schema check**
    - Every call is compared with the tool's input schema before anything runs, so one bad item stops the whole batch.
    - A refusal starts with `Nothing ran: `, names the key as in `items[1].dryrn`, and suggests the closest key or lists the accepted ones.
2. **Shape fixes**
    - Common slips with one clear meaning are repaired instead:
        1) a single flat operation, one `items` object, or a list of path strings becomes `items[]`;
        2) an option beside `items` applies to every entry; an entry of `read-whole-files` or a web tool can override an option the tool itself has, such as `allowMissing` or `timeoutMs`, and any other different value in an entry is refused;
        3) key names ignore case, `_`, and `-`, and common aliases work (`file_path` and `path`, `from`/`to`, `overwrite` for `force`, `glob` for `filePattern`, `maxDepth` for `depth`, `-A`, `-B`, `-C` for `afterLines`, `beforeLines`, `contextLines`, and in `run-sqlite-sql` only `database`, `db`, `file`, or `db_path` for `path`);
        4) `"true"`, number strings, and JSON-encoded arrays or objects are parsed, one non-empty string for `paths`, `queries`, `filesToStage`, or `objects` becomes a list of one (text joined with commas or line breaks is refused, except in `queries`), one `excludePatterns` glob or one `pids` number becomes a list, a choice such as `hash` loses the quotes around it, and `null` counts as not given;
        5) `end_line` works in `read-file-lines`, but not together with `tail_lines`, while `read-whole-files` with line keys is refused and points there;
        6) one flat Redis command is wrapped, and its numbers become strings;
        7) an empty `[]` or `""` counts as not given when another field names the same input, and an empty choice such as `mode: ""` means the default.
    - An empty target on its own is refused, as in `paths is empty`, while empty texts such as `content: ""` and `replacement: ""` stay values.

### 3. Paths

1. **Resolution**
    - Prefer absolute paths.
    - Relative paths resolve against the server's working directory, or against `root`, which `read-whole-files`, `read-file-lines`, `write-file`, `replace-text-block`, `edit-lines-by-number`, `search-file-contents`, `find-paths-by-attributes`, and `get-path-info` take beside `items` or `paths` (also spelled `cwd`, `base`, `baseDir`).
    - `root` must be absolute (`.` counts as not sent); it also joins the relative `content_path`, `old_string_path`, and other payload paths of an entry (not `args_path`), and a `search-file-contents` or `find-paths-by-attributes` entry without `path` searches `root`. A `root` inside one `items` entry applies to that entry only.
    - A leading `~` expands to the home directory.
    - On Windows a Git Bash drive path such as `/c/work/a.txt` resolves to `C:\work\a.txt`.
    - A path wrapped in matching quotes, such as `"C:/work/a.txt"`, is unwrapped when the inner value is absolute, because some models send JSON strings with the quotes still inside.
    - An `http://` or `https://` address given as a path to read is refused, and the error names `fetch-page-text`, `read-whole-files` with `isUrl: true`, and `download-url-to-file`.
2. **Missing paths**
    - When a path does not exist, the file, path, search, and git tools, `convert-html-to-text`, and `run-sqlite-sql` name the nearest existing folder, the closest entry names, and the same name one folder level away when it is found there.
    - The same hint covers payload files such as `content_path`, `old_string_path`, `pattern_path`, `messagePath`, and `sql_path`, and the `args_path` file.
    - `run-sqlite-sql` adds the hint to `Database file not found` and still ends with `pass create:true to create it`.
    - A new `write-file` target or a database opened with `create: true` gets no hint.
3. **Access scope**
    - There is no allowed-root restriction; the server reaches any path the process user can.
    - Git tools require an explicit `path` on every call.

### 4. Large Arguments

1. **Argument file**
    - Any tool can read its arguments from a JSON file: `{"args_path":"/abs/path/to/args.json"}`.
    - Optional `args_offset`/`args_length` slice that file, which may start with a UTF-8 BOM.
2. **Per-field files**
    - Large values can come from `content_path`, `old_string_path`, `new_string_path`, `replacement_path`, `pattern_path`, `messagePath`, or `sql_path`.
    - Give the text or its file, not both; an offset or length without the file is refused.
    - Except for `sql_path`, a matching offset and length pair, such as `content_offset`/`content_length` or `messageOffset`/`messageLength`, slices that file in characters.

---

## Responses

### 1. Envelope

1. **Shape**
    - In the default `off` mode every call returns one compact envelope: `{data, durationMs}`, plus `error` only on failure.
    - Lossless mode and the lossless host profiles return plain `content` text instead, as Host Profiles and Configuration describe.
2. **Fields**
    - `data.content`: the result body (file contents, search lines, diffs, listings), exactly once.
    - `data.structuredContent`: tool-specific metadata only (counts, paths, backends); it never duplicates the body.
    - `durationMs`: the tool's wall-clock duration.
    - `_meta.fsMcpResult`: status, duration, content type, and whether structured content is present.
    - `isError`: set on tool failures.
3. **Batch results**
    - Batch tools add per-item `{index, ok, data}` entries plus `succeededCount`, `failedCount`, and `totalCount`.
    - A batch is marked as an error only when every item fails.
    - Image blocks of a batch (`read-whole-files` images, converted ones included) are appended to the top-level `content` in item order, and the item's body line reads `- [i] OK <path> (<mime>, N bytes)`.
    - `write-file`, `replace-text-block`, `edit-lines-by-number`, `create-folder`, `copy-path`, `move-path`, and `delete-path-permanently` return one line per successful item, with only what the request did not say: a replacement count other than 1, the line range and the new line count, the bytes written, a legacy encoding, a change of encoding or line endings, or `already absent`.
    - In lossless mode these lines, and the `get-path-info` lines of missing paths, add `at <resolved path>` when the requested path was relative, started with `~`, or was a Git Bash path.
    - Neighboring successful items with the same path and note share one line, such as `- [1-3] OK <path>`; a failed item always has its own line with the full reason.

### 2. Host Profiles

1. **Detection**
    - At `initialize` the server matches `clientInfo.name` exactly and applies that host's profile to later calls; a new `initialize` replaces it.
    - Each `initialize` writes one stderr line: `rust-fs-mcp: initialize client="<name>" version="<ver>" protocol="<requested>" host=<host>`.
2. **Profiles**
    - Format: client name, host, result shape, output budget:
        1) `codex-mcp-client`: Codex, lossless, 30,000 bytes;
        2) `Code - OSS`, `Visual Studio Code`, `Visual Studio Code - Insiders`: GitHub Copilot in VS Code, lossless, 30,000 bytes;
        3) `copilot-cli`: GitHub Copilot CLI, lossless, 19,000 bytes;
        4) `gemini-cli-mcp-client`: Gemini CLI, lossless, 30,000 bytes;
        5) `opencode`: OpenCode, lossless, 30,000 bytes;
        6) `claude-code` or any other name: default envelope, 30,000 bytes.
    - The server sends no `instructions`; each tool carries a description in `tools/list` (what it replaces, how to batch, what fails, which neighbor fits better), a parameter carries a note only where its name and type mislead, and the full guide lives in `docs/<host>/FS.md`.
3. **Reason**
    - Claude Code passes the serialized `structuredContent` to the model, so the default envelope keeps the body there.
    - Gemini CLI reads only `content`, OpenCode uses `content` whenever it is non-empty, VS Code shows serialized `structuredContent` in place of the text, and Codex prefers `structuredContent` and drops images, so those hosts get the body in `content`.
    - Copilot CLI saves tool output over 20 KiB to a file and hands the model only a path and a preview, so its budget stays below that.
4. **Verified names**
    - A 2026-11-07 run against live hosts recorded `claude-code` (Claude Code 2.1.318), `codex-mcp-client` (Codex 0.166.0), `copilot-cli` (Copilot CLI 1.0.107), `gemini-cli-mcp-client` (Gemini CLI 0.67.0), and `opencode` (OpenCode 2.2.5).
    - VS Code was not launched: `Code - OSS` comes from the VS Code source, and the two official names are the documented product names.
    - `gemini mcp list` checks servers with a test client named `mcp-test-client`, which gets the default envelope; a Gemini CLI session sends `gemini-cli-mcp-client`.
    - An unmatched name falls back to the default envelope; the stderr line shows the name a host actually sends.

### 3. Output Budget

1. **Default**
    - A result is bounded server-side to 30,000 bytes, or 19,000 bytes for Copilot CLI, so it stays under the host's MCP output cap, such as Claude Code's 25,000-token default.
2. **Override order**
    - The first value found wins:
        1) `output.max_bytes` in config.toml;
        2) the legacy `RUST_FS_MCP_OUTPUT_BYTES` environment variable;
        3) `MAX_MCP_OUTPUT_TOKENS`, scaled at 1.2 bytes per token;
        4) the host profile default, 19,000 bytes for Copilot CLI.
    - With none of them set, the budget is 30,000 bytes.
    - A configured value is held between 4,096 and 1,000,000 bytes.
    - The `anthropic/maxResultSizeChars` `_meta` in `tools/list` always uses the Claude Code budget, whatever host is connected.
3. **Truncation**
    - An oversized body is cut in place with a notice and `outputTruncated`, measured in the bytes that are sent: plain in lossless mode, JSON-escaped in the default envelope.
    - For Claude Code in lossless mode, a reply that is over the budget in bytes but not in characters is sent whole, up to 1.25 times the budget, because Claude Code counts characters; plain ASCII text is still cut at `max_bytes`.
    - In a batch the smallest items stay whole, and only the larger ones share the cut.
    - A truncated `read-whole-files` item ends with `next: offset=N or start_line=M`, where `M` is for `read-file-lines`; the `start_line` part is left out when the line is not known, as in a PDF. A truncated `fetch-page-text` item ends with `next: offset=N`, and a truncated `read-file-lines` item with `next: start_line=N`.
    - When a batch has too many items to show, the result still lists every failure by number (`failed items: 17, 20-30`) and marks the successes it leaves out as `not shown`: call a read again with only those items, and do not run a write again.
    - A failed call also carries its error reason in the plain `content` text.

### 4. Configuration

1. **File location**
    - `~/.config/rust-fs-mcp/config.toml`, read once per process; restart the server after editing it.
    - `RUST_FS_MCP_CONFIG` overrides the path; an empty value or `none` skips the file.
    - A missing file keeps the defaults; an invalid key keeps its default and logs a warning to stderr, with `<hidden>` in place of a key name that is not a plain identifier.
    - Annotated template with every key: [docs/config.example.toml](docs/config.example.toml).
2. **Lossless mode**
    - `compress = "lossless"` returns the result as one plain `content` text block with no `structuredContent`, because Claude Code forwards `structuredContent` instead of `content` when both exist.
    - Bodies skip JSON escaping and repeated metadata; structured fields the text lacks follow as one `[meta] {...}` line.
    - `[meta]` leaves out fields the text already states, such as `finalUrl`, the `replacements` of `replace-pattern-in-files`, or the `truncated` mark of a cut batch item (a cut `show-folder-tree` item still shows its own `truncated: true`), off flags such as `truncated: false`, and the size of a `read-whole-files` that shows the whole file; successful items of the write tools named in Batch results send none.
    - Duration and status move to `_meta.fsMcpResult`.
    - Result bodies are never rewritten, so exact-content guarantees hold.
    - `compress = "off"` forces the default envelope for every host; leaving `compress` unset follows the host profile.
3. **MySQL connection**
    - A `[mysql]` section with `host` and `user` turns on `query-mysql-readonly`; without both keys the tool stays off and a warning goes to stderr.
    - `port` defaults to 3306, and `database` is the optional default schema.
    - The password comes from the first source set, in this order:
        1) `password_env`, the name of an environment variable that holds the password;
        2) `password_dpapi`, a file sealed with Windows DPAPI by the current user;
        3) `password`, plain text in the config file, discouraged.
    - `connect_timeout_ms` (default 10000) bounds the TCP connect.
    - `query_timeout_ms` (default 10000) and `max_rows` (default 1000) are the defaults and the upper bounds for the `timeout_ms` and `maxRows` arguments.
    - `password_dpapi` works on Windows only; other platforms report an error that points to `password_env`.

```toml
[output]
compress = "lossless" # "off" | "lossless"; unset follows the host profile
max_bytes = 30000 # replaces the RUST_FS_MCP_OUTPUT_BYTES env var

[mysql]
host = "db.example.invalid" # required
port = 3306 # default 3306
user = "reader" # required
database = "sample_db" # optional default schema
password_env = "SAMPLE_DB_PASSWORD" # first choice: name of an environment variable
# password_dpapi = "~/.config/rust-fs-mcp/mysql-password.dpapi" # second choice: Windows DPAPI file
# password = "..." # last choice: plain text, discouraged
connect_timeout_ms = 10000 # default 10000
query_timeout_ms = 10000 # default 10000; upper bound for timeout_ms
max_rows = 1000 # default 1000; upper bound for maxRows
```

4. **Redis connection**
    - A `[redis]` section is the target `default`, and each `[redis.<name>]` section adds a named target; a name is 1 to 32 letters, digits, `_`, or `-`, and any other section name is ignored with a warning.
    - `host` is required; a target without it stays off and a warning goes to stderr, and `run-redis-command` is listed only while at least one target is valid.
    - `port` defaults to 6379, `user` is optional, and `db` (default 0) is the logical database a call uses unless it passes `db`.
    - The password comes from the first source set, in the same order as MySQL: `password_env`, then `password_dpapi`, then `password`.
    - `connect_timeout_ms` (default 10000) bounds the TCP connect.
    - `command_timeout_ms` (default 10000) and `max_items` (default 1000) are the defaults and the upper bounds for the `timeout_ms` and `maxItems` arguments.

```toml
[redis.local]
host = "127.0.0.1" # required
port = 6379 # default 6379
# user = "reader" # optional
db = 0 # default 0
password_env = "SAMPLE_REDIS_PASS" # first choice: name of an environment variable
connect_timeout_ms = 10000 # default 10000
command_timeout_ms = 10000 # default 10000; upper bound for timeout_ms
max_items = 1000 # default 1000; upper bound for maxItems
```

5. **DPAPI password file**
    - Seal the password once as the Windows user that runs the server; DPAPI ties the file to that user, so another account cannot unseal it.
    - The script reads the password without echoing it and writes only the sealed bytes; the target directory must already exist.
    - Point `password_dpapi` at the file the script writes.

```powershell
Add-Type -AssemblyName System.Security
$secure = Read-Host -AsSecureString "MySQL password"
$bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
$plain = [Text.Encoding]::UTF8.GetBytes([Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr))
[Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
$sealed = [Security.Cryptography.ProtectedData]::Protect($plain, $null, 'CurrentUser')
[IO.File]::WriteAllBytes("$HOME\.config\rust-fs-mcp\mysql-password.dpapi", $sealed)
```

6. **Web transport**
    - Every `[web]` key is optional, and an invalid value keeps its default with a warning to stderr. `profile`, `proxy`, and `identity_retry` work only on the `wreq` transport; [Web](#6-web) describes what each one does to a request.
    - `transport` is `"wreq"` (default) or `"ureq"`; a build with `--no-default-features` has only `ureq`.
    - `profile` is `"chrome149"` (default) or `"chrome148"`; any other `chrome<digits>` name is accepted and runs as `chrome149`.
    - `proxy` is a proxy URL such as `"http://127.0.0.1:8080"`; an empty value means none.
    - `identity_retry` (default `true`) asks once more after a bare HTTP 403.
    - `browser` (default `false`) lets `fetch-page-text` open a refused or script-drawn page in an installed Chrome, Chromium, Brave, or Vivaldi, headless and with an empty profile. Set it to `true` for Reddit and other sites that answer with a JavaScript check; it has no effect while `proxy` is set.

```toml
[web]
transport = "wreq" # "wreq" | "ureq"
profile = "chrome149" # default; or "chrome148"
# proxy = "http://127.0.0.1:8080" # optional; empty or omitted = none
identity_retry = true # bare-403 one-shot alternate-profile retry (buffered GET)
browser = true # default false; opens refused and script-drawn pages in an installed browser
```

7. **Upfront tools**
    - `defer` under `[tools]` is a one-line list of tool names that a schema-deferring host loads on demand; unset, every tool of the `alwaysLoad` set loads upfront.
    - A deferred tool stays listed and callable, and a name that is not a listed tool is ignored with a line on stderr.

```toml
[tools]
defer = ["show-git-revision", "compare-two-files"] # loaded on demand; unset keeps the whole upfront set
```

---

## Network And Privacy

1. **When the server connects**
    - The server connects only while a call asks for it: `search-web`, `fetch-page-text`, `download-url-to-file`, `read-whole-files` with `isUrl`, `query-mysql-readonly`, and `run-redis-command`.
    - It sends no telemetry, and the web tools need no account or API key; cookies that sites set stay in memory and are gone when the server exits.
2. **Search engines**
    - `search-web` sends your query text to an outside search engine: Google (`cse.google.com`) first, then DuckDuckGo (`html.duckduckgo.com`), Yandex (`yandex.com`), and Seznam (`search.seznam.cz`), each only when the ones before it gave no hits.
    - One query can therefore reach up to four services; a named `engine` keeps it to that one.
    - When an engine fails, the later ones get an empty connection without the query, to find out which of them can be reached.
    - `fetchTop` also requests the pages of the top hits.
3. **Pages and downloads**
    - `fetch-page-text` contacts the site you name and the hosts it redirects to; `download-url-to-file` and `read-whole-files` with `isUrl` contact nothing else.
    - After a site dropped the connection, the server opens empty connections to up to 4 public hosts that answered before, and to the site again, to tell a blocked site from a network outage.
    - When the site refuses the request, `fetch-page-text` sends it a second request under another browser name.
    - With `browser = true` under `[web]`, off by default, it can also open the page in an installed browser. That browser runs the page's scripts and loads what the page embeds, so third parties such as analytics or advertising hosts can see your address; it starts with an empty profile, so it carries none of your logins, cookies, or history.
    - The Wayback Machine (`web.archive.org`) gets the page address when these requests bring no readable page, or when the browser has no result within 6 seconds.
    - A refused URL with credentials or a token-like query key is not sent to the Wayback Machine. A secret inside the URL path is not recognized, so set `fallback: false` for such a URL.
    - `fallback: false` turns all of these steps off; a plain HTTP 403 may still be asked once more at the same site, which `identity_retry = false` under `[web]` stops.
4. **Databases**
    - `query-mysql-readonly` and `run-redis-command` connect only to the hosts in config.toml, without TLS.

---

## Build From Source

### 1. Requirements

1. **Toolchain**
    - Rust 1.98 or newer (edition 2024).
2. **Build prerequisites**
    - The default `web-wreq` feature compiles BoringSSL through `btls-sys`, which needs CMake, a C and C++ compiler, and an LLVM libclang for bindgen, plus NASM on x86_64 Windows. `CMAKE_GENERATOR=Ninja` builds it with Ninja, which must then be installed.
    - Git on PATH: `btls-sys` applies its BoringSSL patches with `git init` and `git apply` during the default `web-wreq` build (skipped when a precompiled or pre-patched native BoringSSL is configured).
    - Point `LIBCLANG_PATH` at the directory that holds libclang (Windows `libclang.dll`, Linux `libclang.so`, macOS `libclang.dylib`), for example in the `[env]` section of a local `.cargo/config.toml` or as an environment variable.
    - The tracked `.cargo/config.toml` is written for the maintainer's Windows host. It replaces crates-io with a `vendor/` directory that Git ignores and sets compiler paths for every host, so in a fresh clone delete the file, or remove its `[source]` tables and override its `[env]` values, before you build; CI deletes it and builds from crates.io.
    - A build with `--no-default-features` skips `wreq` and BoringSSL, keeps the `ureq` transport, and needs only a C compiler; CI checks it with `cargo check --locked --no-default-features`.
    - For the build, its `[env]` section sets `CC`, `CXX`, `CMAKE_GENERATOR=Ninja`, `BORING_BSSL_RUST_CPPLIB=c++`, `LIBCLANG_PATH`, `LIBSQLITE3_FLAGS`, and, for the `x86_64_pc_windows_gnullvm` target, `CC_*`, `CXX_*`, `AR_*`, and `BINDGEN_EXTRA_CLANG_ARGS_*`; an environment variable of the same name wins over each of them.
3. **Runtime**
    - `git` on PATH, only for the git tools.
    - The optional `ast-grep` CLI on PATH, only for `replace-pattern-in-files` `mode: "ast"`.
    - The optional `pdftotext` program, only for PDF text in `read-whole-files`, `fetch-page-text`, and `search-web` `fetchTop`, and the optional `magick` program, only for converting and downscaling images in `read-whole-files`; set `RUST_FS_MCP_PDFTOTEXT` or `RUST_FS_MCP_MAGICK` to an absolute path, or leave them on PATH.
    - Every external program runs without a shell, with each path passed as one argv item.

### 2. Host Build

1. **Output**
    - The binary lands at `target/release/rust-fs-mcp` (`rust-fs-mcp.exe` on Windows).
    - On the maintainer's Windows host, `.cmd\build.cmd offline full` builds the default features from `vendor/`, which is the deployed flavor; `lean` builds `--no-default-features` (no `wreq`, no BoringSSL). A missing argument is asked for in a menu, where Enter picks `offline` and `lean`.
    - The script builds and signs in `target\staging` and only then swaps the binary, so MCP clients can start the previous one during the build; a binary still in use is renamed to `rust-fs-mcp.exe.stale-<n>` and deleted by a later run.

```bash
cargo build --release
```

### 3. Target Build

1. **Cross target**
    - Add the target and pass `--target` on a host that can link it; the release workflow builds each target on its native runner.

```bash
rustup target add aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin
```

---

## Limitations

1. **Git**
    - The git tools need `git` on PATH; there is no in-process git object store.
    - Behavior follows the installed git version, including its submodule and rename-detection defaults.
    - Ownership follows git's `safe.directory` rule, and a repository whose `core.worktree` points elsewhere can be read but not written.
2. **Web**
    - A page that scripts draw is readable only through `fetch-page-text` with `browser = true` under `[web]` and an installed Chromium-based browser; without them, or with `[web] proxy` set, such a page stays unread, and there is no tool to click, type, or log in.
    - Browser emulation and the fallback steps read more sites but do not guarantee access to every one, and nothing solves a CAPTCHA.
    - The search engines are read without an official interface, so a layout change or a refusal can take one out until an update.
3. **ast-grep**
    - `replace-pattern-in-files` `mode: "ast"` needs the `ast-grep` CLI (validated with 0.51.1), found as ast-grep lookup describes; without it the mode returns an install-guidance error, and every other tool is unaffected.
    - The server never falls back to `sg`, which is an unrelated command on Linux.
    - `ast-grep` parses UTF-8 only, so `mode: "ast"` accepts UTF-8 without BOM only.
    - A custom `lang` needs its file extension mapped with `languageGlobs` in the project's `sgconfig.yml`.
    - Rust macro arguments such as `assert!` and `format!` are token trees, so patterns do not match inside them.
4. **fancy-regex**
    - Each fancy-regex item in `search-file-contents` or `replace-pattern-in-files` runs in a worker process, which costs about 3 ms per item with the warm standby worker (measured 2026-11-11: 8.6 ms against 5.6 ms without look-around); other calls never spawn one.
    - After the first fancy-regex job the server keeps one idle standby worker: the next job takes it and a replacement starts, so at most one idles.
    - On Windows the worker starts with `DETACHED_PROCESS`, so no console host starts per worker.
5. **Time zones**
    - On Windows an IANA name in `TZ` needs ICU (Windows 10 1703 or later); without it a `find-paths-by-attributes` date without an offset errors instead of falling back to UTC.
6. **MCP surface**
    - The server declares only the `tools` capability, because the project focuses on tools; `resources/list` and `resources/templates/list` still answer with empty lists, and `logging/setLevel` still answers too.
7. **MySQL and Redis**
    - Both connect over plain TCP without TLS, and neither gate replaces a database account with few rights; the Security limits items under [Database](#7-database) and [Redis](#9-redis) say what to set up.
    - MySQL authentication covers `mysql_native_password` and `caching_sha2_password` only.
    - Redis is spoken in RESP2 only, with no `HELLO`, and cluster redirects are returned, not followed.
8. **SQLite**
    - `run-sqlite-sql` has no statement gate; `readOnly: true` is the only read-only switch, and a path is reachable whenever the process user can open it.
    - Extension loading and `sqlite3` shell dot-commands are unavailable, and `file:` URIs are rejected.

---

## Development

### 1. Checks

1. **CI checks**
    - CI runs these checks on every push to `main` or a `**/main` branch, on every pull request, and on manual dispatch.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

2. **Targets**
    - CI runs clippy, build, and tests on `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-apple-darwin`, each on its native runner.
    - Each target job uses the runner's `git` and, on Linux and Windows, installs the other build tools (`cmake`, `ninja`, `perl`, `clang` with libclang and `LIBCLANG_PATH`, `nasm`), which the macOS image already has as far as the build needs them; it then runs `cargo check --locked --no-default-features` before the build, so the `ureq`-only build is checked too.
    - A target job stops after 120 minutes and the MSRV job after 60.
    - A separate MSRV job runs `cargo check --locked --all-targets` on Rust 1.98.0.
    - `cargo clippy --all-targets -- -D warnings` is clean for `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, and `x86_64-pc-windows-msvc`, with the default features and with `--no-default-features`; from the maintainer's Windows host these targets are checked without linking, and CI links and runs them.

### 2. Tests

1. **Test coverage**
    - Unit tests cover core behavior inside each module.
    - `tests/tool_matrix.rs` calls all always-listed catalog tools through dispatch (26, plus `list-processes` on Windows), so the catalog and the dispatcher stay aligned, and checks that `query-mysql-readonly` and `run-redis-command` without their config.toml sections return enable-guidance errors.
    - The MySQL client unit tests run against a test-only loopback server, so they need no database; the Redis client tests do the same with a test-only loopback Redis server.
    - With the `ast-grep` CLI on PATH it runs the `replace-pattern-in-files` `mode: "ast"` rewrite test; without it the rewrite test is skipped.
    - Argument tests send wrong keys, types, and shapes to every catalog tool through dispatch, and stdio tests check that the server exits after stdin closes.
    - Panic tests make a tool panic inside a real stdio server and check that the call gets an error reply with the tool's name, that later calls still work, and that the release profile unwinds.
    - `tests/isolation.rs` drives the real stdio server: a runaway fancy-regex search or replace is killed on time while the same server keeps answering, a crashed worker fails only its item, worker results match the in-process engine, only fancy items spawn a worker, and a worker exits when its parent goes away or its budget passes.
    - It also checks that the idle standby worker serves the next job, is killed at its job's timeout, and exits with its server.
    - `tests/web_runtime.rs` drives the real server's web tools against loopback HTTP servers: profile headers, the bare-403 retry, address and redirect rejection, unreadable pages, charsets, failed and cancelled downloads, and the `ureq` transport.
    - `tests/sqlite_query.rs` runs `run-sqlite-sql` on temporary databases: value types, transactions, lock waits, timeouts, cancel, read-only mode, and row limits.
    - `tests/process_cleanup.rs` drives the real server through a cancelled call, a closed stdin, and a killed server, and checks that every process a tool started is gone and that a stopped git write leaves no lock file.
    - Search-engine parsing is tested on saved result pages in `tests/fixtures/web-search/`.
2. **Test isolation**
    - `.cargo/config.toml` sets `RUST_FS_MCP_CONFIG=none` and clears the output-budget variables, so `cargo test` ignores your personal config.
    - It also sets `LIBSQLITE3_FLAGS`, which gives local builds the SQLite math functions; no test needs them.
3. **Benchmarks**
    - `bench/results/` in the repository keeps benchmark result snapshots; neither they nor the benchmark scripts are part of the crates.io package.

---

## License

1. **Apache-2.0**
    - See [LICENSE.md](LICENSE.md).
