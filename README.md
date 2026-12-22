# rust-fs-mcp

## Overview

1. **What it is**
    - A native Rust stdio [MCP](https://modelcontextprotocol.io) server that gives an AI agent one batch-first toolset for local files, search, git, and the web.
    - It speaks JSON-RPC over stdin/stdout and ships as a single self-contained binary.
    - Tool names and request shapes follow the public fs-mcp contract.
2. **Supported agents**
    - Only these five MCP hosts are supported: Claude Code, OpenAI Codex, GitHub Copilot (VS Code agent mode and Copilot CLI), Gemini CLI, and OpenCode.
    - Each one has its own routing guide under `docs/<agent>/FS.md`; other MCP clients may connect but are not supported.
3. **Highlights**
    - One binary with no Node, Python, or `rg` runtime; `git` on PATH is needed only for the git tools, the optional `ast-grep` CLI only for `file-replace` `mode: "ast"`, and the optional `pdftotext` and `magick` programs only for PDF and non-web image reads.
    - 26 tools across files, directories, paths, edits, content search, git, the web, and SQLite, plus the Windows-only read-only process list `proc-list` (27 on Windows).
    - An optional read-only `mysql-query` tool, one more on any OS, is listed only when config.toml has a `[mysql]` section; its MySQL wire client is built in, with no driver crate.
    - `sqlite-query` runs any SQL on a local SQLite file and is always listed; its SQLite engine is bundled (`rusqlite`, compiled from C), so no `sqlite3` program is needed.
    - An optional `redis-command` tool, one more on any OS, is listed only when config.toml has a `[redis]` or `[redis.<name>]` section; its RESP2 client is built in, with no Redis client crate.
    - In-process path finding with `fd` semantics, pattern replacement with `sd` semantics, and unified diffs on the `similar` library.
    - Batch-first input: same-kind operations take an `items[]` or `paths[]` array and run on a pooled parallel executor.
    - In-process content search on ripgrep's own libraries (`grep-searcher`, `ignore`).
    - Bing-first web search with a dependency-free Bing HTML parser, and Google Programmable Search only when requested.
    - A browser-emulating HTTPS transport (`wreq` with Chrome TLS/HTTP2 profiles, coherent `Sec-Ch-Ua*` client hints, cookie jar, decompression, optional proxy) behind a per-hop SSRF guard, with a tokio-free `ureq` fallback.
    - One compact response envelope, size-bounded to stay under an MCP client's output-token cap.
4. **Documents**
    - Korean version: [README-ko.md](README-ko.md)
    - Source tree: [ARCHITECTURE.md](ARCHITECTURE.md)
    - Routing guides for agent instruction files: [Claude Code](docs/claude/FS.md), [Codex](docs/codex/FS.md), [GitHub Copilot](docs/copilot/FS.md), [Gemini CLI](docs/gemini/FS.md), [OpenCode](docs/opencode/FS.md)
    - License: [LICENSE.md](LICENSE.md)

---

## Quick Start

### 1. Download

1. **Release archive**
    - Download the archive for your platform from the [latest release](https://github.com/jungho-dev/rust-fs-mcp/releases/latest).
    - Direct URL pattern: `https://github.com/jungho-dev/rust-fs-mcp/releases/download/<tag>/rust-fs-mcp-<target>.zip`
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
    - Build from source instead with `cargo install rust-fs-mcp` (Rust 1.98 or newer; the default `web-wreq` feature needs the BoringSSL build prerequisites in Build From Source): [crates.io/crates/rust-fs-mcp](https://crates.io/crates/rust-fs-mcp).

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
    - The binary also accepts an internal `--isolated-worker` flag that only the server passes when it spawns its own fancy-regex worker; never put it in a client config.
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
    - Restart the client; the 26 tools appear in `tools/list`, or 27 on Windows with `proc-list`, and one more each with `mysql-query` when config.toml has a `[mysql]` section with `host` and `user`, and with `redis-command` when it has a `[redis]` or `[redis.<name>]` section with `host`.
2. **Protocol version**
    - The server negotiates `2024-11-05`, `2025-03-26`, or `2025-06-18` automatically, so the client needs no version setting.
    - `ping` returns an empty result, and `logging/setLevel` accepts the standard MCP log levels.
    - `notifications/cancelled` stops the cancelled call's `fs-search` or `path-find` walk, kills its fancy-regex worker, and sends no response for it.
    - A write never stops halfway: a cancelled write tool finishes its write, except a fancy-regex `file-replace` cancelled while planning, which writes nothing.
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
    - `file-read`, `file-read-line-range`, `file-write`, `dir-create`, `dir-list`
2. **Paths and edits**
    - `path-copy`, `path-move`, `path-remove`, `path-stat`, `file-edit`, `file-edit-lines`, `file-replace`, `file-diff`
3. **Search**
    - `fs-search`, `path-find`
4. **Git**
    - `git-status`, `git-add`, `git-commit`, `git-amend`, `git-diff`, `git-show`
5. **Web**
    - `web-search`, `web-fetch`, `web-extract`, `download-to-file`
6. **Database**
    - `mysql-query`, listed only when config.toml has a `[mysql]` section with `host` and `user`
    - `sqlite-query`, always listed
    - `redis-command`, listed only when config.toml has a `[redis]` or `[redis.<name>]` section with `host`
7. **Processes**
    - `proc-list`, listed only on Windows
8. **Annotations**
    - Every tool carries a human-readable `title`, such as `Stage Git Files`, at the top level and in `annotations.title`.
    - `readOnlyHint: true`: `file-read`, `file-read-line-range`, `dir-list`, `fs-search`, `path-find`, `path-stat`, `file-diff`, `proc-list`, `git-status`, `git-diff`, `git-show`, `web-search`, `web-fetch`, `web-extract`
    - `destructiveHint: true`: `file-write`, `file-edit`, `file-edit-lines`, `file-replace`, `path-move`, `path-remove`, `git-add`, `git-commit`, `git-amend`, `download-to-file`
    - `destructiveHint: false`: `dir-create`, `path-copy`
    - `git-add` counts as destructive because `all: true` stages deletions and a path add replaces partially staged hunks.
    - `openWorldHint: true`: `file-read` (for `isUrl` reads), `web-search`, `web-fetch`, `download-to-file`; every other tool declares `false`.
    - `mysql-query`, when listed, declares `readOnlyHint: true` and `openWorldHint: false`.
    - `sqlite-query` and `redis-command`, when listed, declare `readOnlyHint: false`, `destructiveHint: true`, and `openWorldHint: false`; neither carries `anthropic/alwaysLoad`.
    - `_meta` `anthropic/alwaysLoad: true` marks the tools that a schema-deferring host such as Claude Code exposes from the start instead of behind `ToolSearch`: `file-read`, `file-read-line-range`, `file-write`, `dir-create`, `dir-list`, `path-copy`, `path-remove`, `path-stat`, `file-edit`, `file-edit-lines`, `fs-search`, `path-find`, `file-diff`, `git-status`, `git-diff`, `git-show`, `web-search`, `web-fetch`, `web-extract`, `download-to-file`, and `proc-list` on Windows (21 tools on Windows, 20 elsewhere).
    - `file-write`, `dir-create`, `path-copy`, `path-remove`, `file-diff`, and `proc-list` join the original eleven because a deferred tool needs a `ToolSearch` call first, so agents ran the built-in `Write` and Bash `mkdir`, `cp`, and `rm` instead.

### 2. Files And Directories

1. **file-read**
    - Reads text, binary, image, and directory targets in parallel.
    - Each item takes an optional `offset`/`length` slice.
    - `isUrl: true` fetches an HTTP/HTTPS URL through the shared web client.
    - Images: `png`, `jpg`, `gif`, and `webp` return as image blocks; `avif`, `heic`, `heif`, `bmp`, `tif`, `tiff`, `ico`, and `jxl` are converted to lossless `webp` through `magick`, at most 2000x2000, redone at quality 90 when the lossless result passes 3.5 MB. A `png`, `jpg`, `gif`, or `webp` original over 5 MB is downscaled the same way (`downscaledFrom` reports the original size); without `magick` it goes out unchanged.
    - PDF: returns the text from `pdftotext`; `items[].pages` takes `"N"` or `"N-M"` (1-based), each page starts with a `--- page N ---` line, and `pages` on a non-PDF file is an error.
    - `magick` and `pdftotext` resolve through `RUST_FS_MCP_MAGICK` and `RUST_FS_MCP_PDFTOTEXT` (an absolute path), then absolute `PATH` entries; each runs without a shell with the file path as one argv item.
2. **file-read-line-range**
    - Returns a 1-based line range (`start_line`, optional `line_count`) with line numbers, using native streaming.
    - `tail_lines` returns the last N lines with their real 1-based line numbers, plus `totalLines` and `startLine` (shell `tail -n`); combining it with `start_line` or `line_count` is an error.
3. **file-write**
    - Rewrites or appends (`mode`); large content can come from `content_path`.
    - Concurrent calls that write the same file (`file-write`, `file-edit`, `file-edit-lines`, `file-replace`) run one at a time, so no update is lost; `dryRun` previews take no lock.
4. **dir-create**
    - Creates one or many directories.
5. **dir-list**
    - Lists directories with `depth`, `maxEntries`, `includeFiles`, `excludePatterns`, and `allowMissing`.
    - Hides `node_modules/`, `target/`, and `.git/` unless the listed path is inside one; `noDefaultExcludes: true` shows them.
6. **Legacy encodings**
    - Reads and edits decode UTF-16 (BOM) and EUC-KR/CP949 automatically and write edits back in the original encoding.
    - A UTF-16 file without a BOM is decoded too when at least 75% of its NUL bytes sit at the same byte parity and the decoded text has no NUL or control characters.
    - The detected encoding is reported as `encoding`.

### 3. Paths And Edits

1. **path-copy, path-move, path-remove**
    - Copy, move or rename, and delete with `recursive`/`force` flags.
    - Independent paths run in parallel; overlapping paths fall back to a sequential runner.
    - `path-copy` refuses to copy a directory into itself or its own subtree.
2. **path-stat**
    - Returns metadata for many paths at once.
    - `lines: true` adds `lineCount`, `crlfLines`, `lfLines`, `finalNewline`, and `encoding` (detected from the first 64 KiB) for regular files, like shell `wc -l` and `file`; a file with a NUL in its first 8 KiB that does not look like UTF-16 reports `binary: true` instead.
    - `hash: "sha256"` adds `sha256` (lowercase hex, binary files included), like shell `sha256sum`.
    - Both options stream the file in 64 KiB chunks.
3. **file-edit**
    - Applies exact block replacements (`old_string` → `new_string`).
    - `old_string` must match exactly `expected_replacements` times (default 1); otherwise the edit fails with the matching line numbers and changes nothing.
    - An empty `old_string` is rejected.
    - `replace_all: true` replaces every match when `expected_replacements` is omitted; `expected_replacements` wins when both are set.
    - When `old_string` is not found, the error ends with the first hint that applies:
        1) `new_string is already present at line N`;
        2) `lines A-B match except for whitespace`;
        3) `closest line N: <line>`;
        4) `no similar line found`.
    - When a single-line `old_string` is replaced by multi-line text, the new lines take the file's dominant line ending.
4. **file-edit-lines**
    - Replaces, inserts, or deletes by 1-based line number.
    - Preserves the file's original line endings, including a missing final newline.
5. **dryRun**
    - `file-edit` and `file-edit-lines` items take `dryRun` (default `false`): every validation and the encode step run, and only the write is skipped.
    - The result is `Would edit ...` plus a unified diff; an identical edit says `No changes`, and a line-ending-only edit says `Only line endings would change` with `eolChanged`.
    - A batch with any `dryRun` item uses the full multi-line output; without `dryRun` the responses are unchanged.
6. **file-replace**
    - Runs regex or literal find-and-replace inside files with `sd` semantics, one item per `file_path`; `replacement` is required, and `""` deletes the match.
    - `mode: "regex"` (default) is always multi-line and case-sensitive unless `ignoreCase: true`, not smart-case like `fs-search`; `dotAll` and `wordMatch` are optional.
    - Look-around and backreferences switch to fancy-regex; an invalid regex errors with no literal fallback.
    - Each item takes `timeout_ms` (default 25000) and has a 256 MiB result cap.
    - A fancy-regex item runs in a kill-able worker process that streams match spans back as it finds them, so only the result cap and `maxReplacements` bound it; the worker is killed at the item's `timeout_ms`, and a kill or worker crash fails the item, writes nothing, and leaves the server running.
    - The replacement expands `$1`, `${1}`, `${name}`, and `$$`; an ambiguous `$1a` or `$1_x` and an unknown group reference are rejected.
    - `mode: "literal"` inserts the replacement verbatim; `mode: "ast"` rewrites by ast-grep pattern and template, keeping the outermost of nested matches like `ast-grep -U`.
    - `maxReplacements` caps the matches in file order (`0` replaces all, like `sd -n`); `expectedReplacements` writes nothing on a count mismatch.
    - Every item is planned in memory before any write, so one failing item writes nothing; same-file items apply in order.
    - Files of 512 KiB or more build each item's unified diff preview from the replacement edit spans instead of a full Myers diff, and fall back to the full diff when spans exceed 250,000 or a shape is unsupported.
    - `dryRun: true` on any item previews the whole call; applied edits return each item's unified diff too.
    - UTF-8 (BOM kept), UTF-16 LE/BE BOM, and EUC-KR/CP949 files are written back in their original encoding.
    - Differences from `sd`:
        1) `wordMatch` wraps the whole pattern as `\b(?:...)\b`, so an alternation stays word-bounded;
        2) `^` and `$` work on CRLF files;
        3) look-around and backreferences work instead of erroring;
        4) an unknown group reference errors instead of inserting empty text;
        5) backslash escapes such as `\n` in the replacement are kept verbatim, not unescaped.
7. **file-diff**
    - Compares `path` with `otherPath`, or with inline `content` or `content_path`, as a git-style unified diff without git.
    - Options: `contextLines` (3), `ignoreWhitespace` (`git diff -b`), and `algorithm` `myers` (default), `patience`, or `histogram`.
    - CRLF and LF are folded before comparing and reported as `eolChanged`; binary files are refused, and each side is limited to 64 MiB.
    - Both sides decode UTF-8, UTF-16, and EUC-KR.
    - A long diff is capped near the output budget with `truncated: true` while the insertion and deletion counts stay exact.
8. **ast-grep lookup**
    - The server resolves the `ast-grep` CLI for `file-replace` `mode: "ast"` in this order:
        1) `RUST_FS_MCP_AST_GREP`, absolute or relative to the server's working directory; a `.cmd`, `.bat`, or `.ps1` wrapper resolves to the npm native executable or errors;
        2) on Windows, the server executable's folder, System32, and the Windows folder, in the Rust standard `Command` order;
        3) absolute `PATH` entries, skipping empty and relative ones;
        4) the native executable of an npm `@ast-grep/cli` install next to an `ast-grep.cmd` shim.
    - On Windows the child runs in a Job Object, so a timeout also ends its descendants; on Unix it gets its own process group, killed as a whole.
    - When the server has a console, as under Claude Code's hidden conhost, the child inherits it; without one the server keeps `CREATE_NO_WINDOW`, about 7 ms more.

### 4. Search

1. **fs-search**
    - Runs ripgrep-compatible regex content search in-process and returns the batch result directly.
2. **Flags**
    - `ignoreCase`, `literal` (`rg -F`), `wordMatch` (`rg -w`), `multiline` (`rg -U`), `contextLines`, `includeHidden`, `filePattern`, `maxResults`, `maxColumns`, `respectGitignore`, `encoding`
3. **Defaults**
    - Smart-case when `ignoreCase` is omitted.
    - Repository `.gitignore` files are respected; `respectGitignore: false` includes ignored files.
    - Lines longer than `maxColumns` (500) are clipped around the match.
4. **Results**
    - Results are sorted by path.
    - Collection stops at the response budget with `limitReached: true`.
    - A timeout returns the matches found so far with `timedOut: true`.
    - A missing search path is an error, not zero matches.
    - `totalCount` counts matched lines only, excluding file headings and context lines; with `limitReached: true` it counts the returned match lines, a lower bound.
5. **Pattern flavor**
    - Rust regex: a linear-time engine with Unicode-aware `\d \w \b`, so Korean word boundaries work.
    - Look-around and backreferences switch to fancy-regex, bounded by a backtrack limit and run in a kill-able worker process stopped at `timeout_ms` + 1 s; a kill or worker crash fails only that item, and the server keeps running.
    - An invalid regex, including a fancy-regex syntax error, falls back to a literal search once, and the backend label names the error at its position in your pattern.
    - Engine limits, such as an unsupported Unicode-mode change, the recursion depth, or the compiled size, stay errors.
    - `wordMatch` validates the pattern alone before wrapping it, so an unbalanced `)` is a syntax error and `(?x)` comments work.
6. **Other behavior**
    - Binary files are skipped.
    - Large patterns can come from `pattern_path`.
    - `^` and `$` match at line edges in CRLF files as in LF files, so `off$`, `^$`, and `^\s*$` return the same lines for both.
    - A line-by-line search drops the one terminating CR of each line before matching, so `\r` or `\r$` does not match at a CRLF line end; set `multiline: true` to match the CR itself, as in `off\r\n`.
7. **path-find**
    - Finds files and directories by name regex or glob with `fd` semantics, without reading contents, on the same `ignore` walk as `fs-search`.
    - `pattern` is a smart-case regex, and `glob` is a glob with `|` alternatives; both match the entry name, directories included.
    - `fullPath: true` matches the root-relative `/` path instead, where `*` stops at `/`, so use `**/*.rs` for any depth.
    - Hidden entries are skipped unless `includeHidden: true` or the pattern or glob starts with `.`.
    - Repository `.gitignore` files are respected like `fs-search`; `node_modules/`, `target/`, and `.git/` are skipped unless `noDefaultExcludes: true` or the root is inside one.
8. **path-find filters**
    - `type` (`any`, `file`, `directory`, `symlink`), `extension` (`rs|toml`), `empty`, `minDepth`/`maxDepth`, `excludePatterns` (`fd --exclude`), and `followLinks`.
    - `size` follows `fd -S`: `+10k` at least, `-1M` at most, `500b` exactly; a unit is required, `k` is 1000 and `ki` is 1024, and only files match.
    - `changedWithin` and `changedBefore` take a duration (`30m`, `2h`, `7d`, `2w`) or a date (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, RFC 3339, `@epoch`).
    - A date without an offset is local time, like `fd`: a DST overlap takes the later instant, and a gap takes the pre-transition offset.
    - `TZ` is honored as a TZif path, an IANA name, or a POSIX rule; without `TZ` the system zone applies, and on Windows an IANA name needs ICU (Windows 10 1703 or later) or the date errors.
9. **path-find output**
    - The first line is `<root>:`, then root-relative entries with `/` separators; directories end with `/`.
    - `details: true` appends a tab, the size in bytes, a tab, and the UTC RFC 3339 modification time.
    - `lines: true` appends a tab and each file's line count (`binary` for a binary file), replacing `find | xargs wc -l`.
    - `sortBy` is `path` (default, component-wise), `modified` (newest first), `size` (largest first), or `lines` (most lines first, implies `lines`); `maxResults` keeps the exact first entries in that order.
    - `limitReached: true` or `timedOut: true` marks partial results.

### 5. Git

1. **Execution**
    - Every git tool requires a `path` and runs the git CLI inside that worktree.
    - The toplevel is found by walking ancestor `.git` markers (standard gitdir or `gitdir:` file) and cached per requested path, skipping the `git rev-parse` spawn; `GIT_DIR`/`GIT_WORK_TREE`/`GIT_CEILING_DIRECTORIES`, bare repos, UNC paths, and ambiguous shapes fall back to `git rev-parse`.
    - `git` is resolved from absolute PATH entries only.
    - Git children run with `GIT_TERMINAL_PROMPT=0`, so git never prompts for credentials on the console.
    - On Windows a git child inherits the server console when one is attached and gets `CREATE_NO_WINDOW` otherwise.
    - A missing path reports `Path does not exist`, a path git does not recognize as a repository reports `Not a git repository`, and any other failure reports `Cannot open the git repository at <path>` with git's own message.
2. **git-status**
    - Runs `status --porcelain --branch`.
3. **git-add**
    - Stages paths, with `all`/`update`/`force`.
4. **git-commit**
    - Injects a default committer identity so commits succeed without local git config.
    - Accepts an optional author override and supports `amend`/`allow-empty`/`no-verify`.
    - The message must start with a Conventional Commit header: a lowercase English type, with the summary in any language.
5. **git-amend**
    - Rewrites the last commit: `--no-edit` when no message is given, otherwise a validated new message.
    - Supports author override or reset-author, staging, `allow-empty`, and `no-verify`.
6. **git-diff**
    - Runs `git diff` with `staged`, `nameOnly`, `stat`, `source`/`target`, `contextLines`, `check`, and path filters.
7. **git-show**
    - Renders an object (or `objects[]`) and an optional `object:path` through `git show`.
8. **Option guard**
    - Revision inputs that begin with `-` are rejected, so a revision cannot smuggle a git option.

### 6. Web

1. **web-search**
    - Runs one query, `queries[]`, or `items[]` (parallel) and returns numbered title, URL, and snippet hits; `maxResults` default 10, max 20.
    - Engine `auto` (default): Bing HTML (`www.bing.com/search`) first; DuckDuckGo HTML (form POST) when Bing fails or finds nothing; Google Programmable Search through the `cse.google.com` element endpoint only when `engine: "google"` is chosen; a fallback result names the failed engine.
    - Bing parses `li.b_algo` results with a dependency-free parser, decodes `bing.com/ck/a` redirect links, and drops ads and non-http links; `page` (1-10, default 1) paginates Bing only (`first = (page - 1) * 10 + 1`), and a `page` above 1 with any other engine returns an error.
    - Engine names are `auto`, `bing`, `duckduckgo`, and `google`; `ddg` is accepted as an alias for `duckduckgo`.
    - Google uses public whole-web search-engine ids with a cached `cse_token` (10 minutes), refreshed once when Google rejects it; the element endpoint is unofficial and can change, so Google runs only on request.
    - `fetchTop: N` (max 5) also returns the readability text of the top N hits, `fetchChars` (default 3000) each, fetched in parallel; a blocked page becomes a one-line `(fetch failed: ...)` note.
    - `lang` sets the interface language; default `ko` for a Korean query, else `en`; every request of one query shares one `timeoutMs` budget (default 15000).
    - Measured through `claude -p` (Sonnet, 5 current-version questions, 2 runs each) against the built-in WebSearch: 9/10 vs 6/10 correct answers, 5.7 s vs 11.6 s wall time, 2.5 vs 3.3 turns, $0.014 vs $0.065 per question.
2. **web-fetch**
    - Fetches one or many URLs over HTTP/HTTPS without a browser.
    - Output modes: `markdown` (default), `text`, `links`, `readability` (main content), or raw `html`.
    - Pages long rendered text with `offset`/`maxChars`.
    - Relative links and redirect targets resolve per RFC 3986: query-only and fragment-only references, dot segments, and `//host` forms; a reference that carries its own scheme, in any letter case and including non-HTTP schemes such as `mailto:`, is kept as written.
    - A bot challenge (Cloudflare, Vercel, AWS WAF, DataDome, Akamai, or a generic JavaScript/cookie check) is named in the error instead of being returned as content, including a challenge page served with HTTP 200.
    - With `fallback` (default `true`), a challenged page or an HTTP 403/429/503 is retried through the closest Wayback Machine snapshot with HTTP 200, which can be outdated.
    - A fallback result names its source in the header line and in the structured `via`, `sourceUrl`, `originStatus`, and `originBlockedBy` fields; its structured `status` is the snapshot's status, not the origin's.
    - The fallback requests share one `timeoutMs` budget, so an item waits at most about twice `timeoutMs`.
    - A host that resolves to loopback skips fallback.
    - The fallback drops the URL fragment and skips a URL with userinfo or a token-like query key (`token`, `signature`, `session`, `code`, `key`, `X-Amz-*`, and similar names), so signed links and tokens never reach archive.org; ordinary queries such as `?id=5` still go.
    - When the fallback fails, the error lists the reason, and `fallback: false` returns only the origin error.
3. **web-extract**
    - Converts HTML you already hold (inline or a local file) into markdown, text, links, or readability, fully offline.
    - HTML nested deeper than 256 levels is flattened at that depth; the same parser serves `web-fetch`.
4. **download-to-file**
    - Downloads one or many URLs, streamed to a temp file and renamed into place.
    - `overwrite: true` replaces an existing file through that rename without deleting it first, so a failed download or rename leaves the original in place.
    - Items that share a destination in one batch run in order instead of in parallel; without `overwrite` the later item fails with `File already exists`.
5. **Transport and identity**
    - The default transport is `wreq` (feature `web-wreq`, on by default; it pulls in `wreq` with its `stream` feature, `wreq-util`, `tokio`, and `futures-util`), with TLS/HTTP2 browser emulation through `wreq` and `wreq-util`; `transport = "ureq"` in `[web]`, or a build with `--no-default-features`, keeps the legacy `ureq` path and its fixed older header set.
    - On the `wreq` transport, `[web] profile` selects the emulated Chrome profile: `chrome149` (default) or `chrome148`; config accepts any lowercase `chrome<digits>` name, but at run time only `chrome148` (compared after trimming and ignoring case) selects that profile and every other name runs as `chrome149`.
    - Requests send the profile's Windows User-Agent (Chrome/149.0.0.0 or Chrome/148.0.0.0) with matching `Sec-Ch-Ua*` client hints plus Accept, Accept-Language, Accept-Encoding, Sec-Fetch, Upgrade-Insecure-Requests, and Priority defaults; an unset or blank `userAgent`, the built-in default UA, or the profile's own UA uses the profile headers, a custom UA whose Chrome major is 148 or 149 (with `Edg/`, `EdgA/`, `EdgIOS/`, `Edge/`, or `OPR/` excluded case-insensitively) uses the matching profile's headers, hints, and transport emulation, and any other custom UA keeps the profile headers but drops `sec-ch-ua`, `sec-ch-ua-mobile`, and `sec-ch-ua-platform`; a custom UA with CR, LF, or NUL fails with `Invalid User-Agent header value`.
    - On the `wreq` transport, response cookies are kept in an in-memory jar for later requests, and responses are decompressed for `gzip`, `br`, `deflate`, and `zstd`.
    - One `timeoutMs` deadline covers the whole redirect chain and any identity retry; the SSRF check and pinned DNS repeat on every redirect hop.
    - On the `wreq` transport, response bodies stream as chunks arrive and the body cap applies to decompressed bytes: `web-fetch` aborts as soon as a chunk would cross `maxBytes`, and `download-to-file` writes only complete chunks that stay within the cap before aborting on the crossing chunk.
    - On the `wreq` transport, `[web] proxy` routes requests through an optional proxy; `localhost`, `127.0.0.1`, and `::1` bypass it. When a proxy is configured, the proxy resolves the target, so DNS pinning applies only to direct connections; private targets are still rejected locally, and a malformed proxy URL fails the request with a sanitized error.
    - On the `wreq` transport, `identity_retry` (default `true`): a buffered GET fetch that gets a bare HTTP 403 with no bot challenge while profile headers were used (not a custom `userAgent`) retries once with the alternate profile inside the same deadline; a challenge 403, custom `userAgent`, form POST, and streaming `download-to-file` skip the retry; the first response's cookies stay in the shared jar for the retry; if the retry request errors, the original response is returned, and a second 403 is kept.
    - Challenge detection and the Wayback fallback are unchanged.
6. **SSRF guard**
    - URLs must be RFC 3986 percent-encoded: raw spaces and control characters are rejected with `Invalid URL` (use `%20` for a space).
    - `web-search`, `web-fetch`, `download-to-file`, and `file-read` with `isUrl` resolve the host and reject non-public addresses: private, link-local, unique-local, CGNAT, multicast/reserved, and embedded-IPv4 IPv6 forms.
    - The check repeats on every redirect hop.
    - Loopback (`localhost`, `127.0.0.0/8`, `::1`) is allowed for local development.
    - Validated addresses are pinned into the connection resolver, so a DNS answer that changes between check and connect cannot redirect the request.
    - With a `[web] proxy`, the proxy resolves the target, so DNS pinning applies only to direct connections; private targets are still rejected locally.
7. **Retry**
    - `web-fetch`, `download-to-file`, and `file-read` with `isUrl` retry a connection reset that arrives before any response byte once, because these GET requests are idempotent; a second reset is reported as an error.
8. **Body size**
    - `web-fetch` defaults to 20,000,000 bytes.
    - `download-to-file` defaults to the 200,000,000-byte hard ceiling.
    - An explicit `maxBytes` can move either value up to that ceiling.

### 7. Database

1. **mysql-query**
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
        6) `SLEEP`, `BENCHMARK`, lock functions such as `GET_LOCK`, replication wait functions, and `LOAD_FILE`;
        7) `EXPLAIN ANALYZE`;
        8) `INTO OUTFILE` and `INTO DUMPFILE`.
    - Keywords inside quoted text and backtick identifiers do not count, so `SELECT 'FOR UPDATE'` passes.
3. **Execution**
    - Every statement runs inside `START TRANSACTION READ ONLY` ... `ROLLBACK`, on a connection that never negotiates multi-statement support.
    - The session carries a server-side time limit: `MAX_EXECUTION_TIME` on MySQL, with `max_statement_time` as the MariaDB fallback.
    - A client-side timeout 2 seconds past that limit drops the connection and sends `KILL QUERY` from a second connection.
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
    - A result cut at `maxRows` or at half the output budget reports `truncated: true`; the metadata also carries `rowCount`, `columnCount`, and `queryMs`.
6. **Wire client**
    - The client is built in, with no driver crate: plain TCP without TLS, and the text protocol (`COM_QUERY`).
    - Authentication supports `mysql_native_password` and `caching_sha2_password`, both the fast path and RSA full authentication.
7. **Security limits**
    - The connection has no TLS, so statements and rows cross the network unencrypted; use it only on a trusted network.
    - The gate is defense in depth, not the boundary: give the tool a database account that is itself read-only.

### 8. SQLite

1. **sqlite-query**
    - Runs SQL on a local SQLite database file, or on `:memory:`; it is always listed and needs no config.toml section.
    - Any statement works: `SELECT`, `INSERT`, `UPDATE`, `DELETE`, DDL, `PRAGMA`, `ATTACH`, `VACUUM`, and multi-statement scripts, which run in order and stop at the first error.
    - Extension loading and `sqlite3` shell dot-commands (`.tables`, `.schema`, `.dump`) are unavailable; read the schema through `sqlite_schema` and `PRAGMA`.
    - `foreign_keys` is ON.
2. **Engine**
    - rusqlite 0.43.0 with the bundled SQLite, compiled from C at build time (module `src/tools/sqlite/`).
    - `.cargo/config.toml` sets the C compiler and archiver for the Windows gnullvm target and `LIBSQLITE3_FLAGS = "SQLITE_ENABLE_MATH_FUNCTIONS"`.
3. **Arguments**
    - `path`: required; a database file path or `:memory:`; `file:` URIs are rejected, and a directory is an error.
    - `sql`: the script; `sql_path` reads it from a UTF-8 file instead.
    - `params`: values for `?` and `?NNN` placeholders by position; `namedParams`: values for `:name`, `@name`, and `$name`, keyed with or without the prefix; a value is null, boolean (1 or 0), integer, number, or string.
    - `readOnly` (default `false`): opens the file read-only, so SQLite refuses every write to it; `VACUUM` (including `VACUUM INTO`) is rejected before it runs, while TEMP tables and query-form `PRAGMA`s still work.
    - `create` (default `false`): a missing file is an error unless `create: true`, and its parent directory must exist; `create` together with `readOnly` is an error.
    - `transaction` (default `false`): wraps the script in `BEGIN IMMEDIATE` (`BEGIN` with `readOnly`) and `COMMIT`; any error rolls everything back.
    - `maxRows`: row cap across all statements, default 1000, at most 10000.
    - `timeout_ms`: time limit for the call and the lock wait, default 30000, at most 600000; the running statement is interrupted past it or on cancel.
4. **Transactions**
    - Each call opens and closes its own connection, so `BEGIN` and `COMMIT` must sit in one call; a transaction left open is rolled back and the call returns an error.
    - Without `transaction: true`, statements before a failing one stay committed.
5. **Results**
    - Rows return as a JSON array with one object per line, keys in column order; a repeated column name gets a `_2`, `_3` suffix.
    - `INTEGER` and `REAL` are JSON numbers and `TEXT` is a string; a `BLOB` or non-UTF-8 `TEXT` becomes `0x` hex, shown up to 256 bytes.
    - A multi-statement call puts `-- statement N` above each row-returning statement's array and ends with `OK (N statement(s), M row(s) affected)`; a single statement that returns no rows reports `OK (M row(s) affected)`.
    - A result cut at `maxRows` or at half the output budget reports `truncated: true`; the metadata also carries `statementCount`, `rowCount`, `columnCount`, `changes`, `lastInsertRowid`, `readOnly`, and `queryMs`.
6. **Safety**
    - There is no statement gate: writes, deletes, and DDL apply at once, and `readOnly: true` is the only read-only switch.
    - A busy or locked database errors with a hint to retry, raise `timeout_ms`, or use `readOnly: true`.

### 9. Redis

1. **redis-command**
    - Runs Redis commands on a target set in the `[redis]` or `[redis.<name>]` sections of config.toml; `tools/list` includes it only when at least one target has a `host`, and a call without a target returns an error that tells how to enable it.
    - Only configured addresses are reachable: the call names a target, never a host or port, and an unknown target errors with the configured names.
    - Reads, writes, deletes, `MULTI ... EXEC`, and admin reads run in order on one connection; commands are argv arrays such as `[["HGETALL","user:1"],["DEL","tmp:1"]]`.
    - Target keys and defaults are in Configuration.
2. **Arguments**
    - `target`: the target name (`[redis]` is `default`, `[redis.<name>]` is `<name>`); optional when exactly one target is configured.
    - `commands`: 1 to 100 argv arrays of strings or numbers, run in order.
    - `db`: logical database for the call, default the target's `db`.
    - `scanAll`: repeats `SCAN`, `SSCAN`, `HSCAN`, and `ZSCAN` until the cursor returns to 0 or `maxItems` is reached.
    - `maxItems`: item cap per reply, never above the target's `max_items`.
    - `timeout_ms`: time limit for the whole call, never above the target's `command_timeout_ms`.
3. **Gate**
    - Every command of the call is checked before anything is sent; one rejection rejects the call:
        1) commands that make the server reach other addresses or change the server itself: `MIGRATE`, `REPLICAOF`, `SLAVEOF`, `FAILOVER`, `SYNC`, `PSYNC`, `REPLCONF`, `SHUTDOWN`, `DEBUG`, `CONFIG` except `GET`/`HELP`/`RESETSTAT`, `MODULE` except `LIST`/`HELP`, and `CLUSTER` changes;
        2) streaming: `SUBSCRIBE` and its variants, `MONITOR` (`PUBLISH` and `PUBSUB` work);
        3) connection state: `SELECT` (pass `db` instead), `AUTH`, `HELLO`, `RESET`, `QUIT`, `CLIENT REPLY`, `CLIENT TRACKING`;
        4) Lua scripting: `EVAL`, `EVALSHA`, `EVAL_RO`, `EVALSHA_RO`, `FCALL`, `FCALL_RO`, `FUNCTION LOAD`, `FUNCTION RESTORE`;
        5) blocking waits (`BLPOP`, `XREAD BLOCK`, `WAIT`, and similar) outside 1 ms to `timeout_ms` minus 500 ms, and a `MULTI` that is nested or has no `EXEC` or `DISCARD` in the same call.
    - Data commands such as `FLUSHDB` and `KEYS` pass the gate.
4. **Execution**
    - Calls are serialized; one idle connection per target is kept for 60 seconds and gets a `PING` before reuse, with one reconnect, and a user command is never retried.
    - A connection that hit an I/O, protocol, or timeout failure, a cancel, or `MULTI` or `WATCH` is closed instead of reused.
    - Each command's socket timeout is the time left until the call deadline.
    - Cluster redirects (`MOVED`, `ASK`) are returned, never followed.
5. **Results**
    - One JSON line per command: `{"cmd":...,"reply":...}`, or `{"cmd":...,"error":...}` for an error reply.
    - A status reply is a string, an integer a number, nil `null`, and an array an array; bulk text is a string when it is UTF-8, otherwise `{"base64":...}`.
    - With `scanAll`, a scan line carries `{"cursor":...,"items":[...]}` as its reply.
    - An error reply outside a transaction stops the batch with `[stopped: command N returned an error; M later command(s) were not sent]`.
    - A reply cut at `maxItems` or at half the output budget carries `truncated: true`; the metadata carries `target`, `db`, `commandCount`, `executed`, `errorCount`, `truncated`, and `elapsedMs`.
6. **Security limits**
    - The connection is plain TCP without TLS, so commands and replies cross the network unencrypted; use it only on a trusted network.
    - There is no read-only mode: writes and deletes apply at once, so read before you change.
    - Give the tool a Redis account (`user`) that itself holds only the rights it needs.

### 10. Processes

1. **proc-list**
    - Lists running processes on Windows only; `tools/list` includes it only there, and a call elsewhere returns an error.
    - It runs the fixed `%SystemRoot%\System32\tasklist.exe /FO CSV /NH` without a shell or PATH search, so caller input never reaches the command line; filtering happens inside the server.
    - `name`: a case-insensitive glob on the image name (`*` and `?`); a pattern without a dot also matches the name without `.exe`.
    - `pids`: exact PIDs, combined with `name` by AND.
    - `maxResults`: 1 to 2000, default 200.
2. **Output**
    - One `PID\tNAME\tMEM_KB\tSESSION` header line, then one line per process.
    - No match is not an error: the result says `0 processes`.
    - The `tasklist` CSV is decoded from CP949, so a Korean session name stays readable.
    - The structured result carries `count`, `truncated`, and `processes`.

---

## Usage

### 1. Batch Input

1. **One call per kind**
    - Pass every same-kind target in one call.
    - Keep read batches near 3-8 files and split larger sets.
    - An oversized item is truncated on its own; the call is never rejected.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"file-read","arguments":{"paths":["src/main.rs","src/lib.rs","Cargo.toml"]}}}
```

### 2. Forgiving Arguments

1. **Shape fixes**
    - The dispatcher absorbs common shape slips before a tool runs:
        1) a single flat operation is wrapped into `items[]`;
        2) key aliases are normalized (`file_path` → `path`, `from`/`to` → `source`/`destination`);
        3) `path-remove` and the metadata tools accept a plain `paths[]` array as well as `items[]`;
        4) an array sent as a JSON-encoded string is parsed back into an array.

### 3. Paths

1. **Resolution**
    - Prefer absolute paths.
    - Relative paths resolve against the server's working directory.
    - A leading `~` expands to the home directory.
    - A path wrapped in matching quotes, such as `"C:/work/a.txt"`, is unwrapped when the inner value is absolute, because some models send JSON strings with the quotes still inside.
2. **Access scope**
    - There is no allowed-root restriction; the server reaches any path the process user can.
    - Git tools require an explicit `path` on every call.

### 4. Large Arguments

1. **Argument file**
    - Any tool can read its arguments from a JSON file: `{"args_path":"/abs/path/to/args.json"}`.
    - Optional `args_offset`/`args_length` slice that file.
2. **Per-field files**
    - Large values can come from `content_path`, `old_string_path`, `new_string_path`, `replacement_path`, or `pattern_path`.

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
    - Image blocks of a batch (`file-read` images, converted ones included) are appended to the top-level `content` in item order, and the item's body line reads `- [i] OK <path> (<mime>, N bytes)`.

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
    - The server sends no `instructions`; usage lives in `docs/<host>/FS.md`.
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
    - The `anthropic/maxResultSizeChars` `_meta` in `tools/list` always uses the Claude Code budget, whatever host is connected.
3. **Truncation**
    - An oversized body is cut in place, measured in JSON-escaped bytes, with a notice and `outputTruncated`.
    - Batch items share the budget water-filling style.
    - A truncated `file-read` or `web-fetch` item ends with `next: offset=N`; a truncated `file-read-line-range` item ends with `next: start_line=N`.
    - A failed call also carries its error reason in the plain `content` text.

### 4. Configuration

1. **File location**
    - `~/.config/rust-fs-mcp/config.toml`, read once per process; restart the server after editing it.
    - `RUST_FS_MCP_CONFIG` overrides the path; an empty value or `none` skips the file.
    - A missing file keeps the defaults; an invalid key keeps its default and logs a warning to stderr.
    - Annotated template with every key: [docs/config.example.toml](docs/config.example.toml).
2. **Lossless mode**
    - `compress = "lossless"` returns the result as one plain `content` text block with no `structuredContent`, because Claude Code forwards `structuredContent` instead of `content` when both exist.
    - Bodies skip JSON escaping and repeated metadata; structured fields the text lacks follow as one `[meta] {...}` line.
    - Duration and status move to `_meta.fsMcpResult`.
    - Result bodies are never rewritten, so exact-content guarantees hold.
    - `compress = "off"` forces the default envelope for every host; leaving `compress` unset follows the host profile.
3. **MySQL connection**
    - A `[mysql]` section with `host` and `user` turns on `mysql-query`; without both keys the tool stays off and a warning goes to stderr.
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
    - `host` is required; a target without it stays off and a warning goes to stderr, and `redis-command` is listed only while at least one target is valid.
    - `port` defaults to 6379, `user` is optional, and `db` (default 0) is the logical database a call uses unless it passes `db`.
    - The password comes from the first source set, in the same order as MySQL: `password_env`, then `password_dpapi`, then `password`.
    - `connect_timeout_ms` (default 10000) bounds the TCP connect.
    - `command_timeout_ms` (default 10000) and `max_items` (default 1000) are the defaults and the upper bounds for the `timeout_ms` and `maxItems` arguments.
    - The connection is plain TCP only; there is no TLS option.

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
    - `[web]` sets the web tools' transport, browser profile, optional proxy, and identity retry; every key is optional, and an invalid value keeps its default with a warning to stderr.
    - `transport` is `"wreq"` (default, browser TLS/HTTP2 emulation through the `web-wreq` feature) or `"ureq"` (legacy client); a build with `--no-default-features` has only the `ureq` path.
    - For the `wreq` transport, `profile` is `"chrome149"` (default) or `"chrome148"`; config accepts any lowercase `chrome<digits>` name, and at run time only `chrome148` (compared after trimming and ignoring case) selects that profile while every other name runs as `chrome149`.
    - `proxy` is an optional proxy URL such as `"http://127.0.0.1:8080"` for the `wreq` transport; an empty value means none, `localhost`, `127.0.0.1`, and `::1` bypass it, and a malformed proxy URL fails the request with a sanitized error.
    - On the `wreq` transport, `identity_retry` (default `true`) retries a bare HTTP 403 once with the alternate profile on a buffered GET that used profile headers and hit no bot challenge; challenge 403, custom `userAgent`, form POST, and streaming `download-to-file` skip the retry, and a retry error returns the original response.

```toml
[web]
transport = "wreq" # "wreq" | "ureq"
profile = "chrome149" # default; or "chrome148"
# proxy = "http://127.0.0.1:8080" # optional; empty or omitted = none
identity_retry = true # bare-403 one-shot alternate-profile retry (buffered GET)
```

---

## Build From Source

### 1. Requirements

1. **Toolchain**
    - Rust 1.98 or newer (edition 2024).
2. **Build prerequisites**
    - The default `web-wreq` feature compiles BoringSSL through `btls-sys`, which needs CMake with Ninja (`CMAKE_GENERATOR=Ninja`), Perl, NASM, and an LLVM libclang for bindgen.
    - Git on PATH: `btls-sys` applies its BoringSSL patches with `git init` and `git apply` during the default `web-wreq` build (skipped when a precompiled or pre-patched native BoringSSL is configured).
    - Point `LIBCLANG_PATH` at the directory that holds libclang (Windows `libclang.dll`, Linux `libclang.so`, macOS `libclang.dylib`), for example in the `[env]` section of a local `.cargo/config.toml` or as an environment variable.
    - The tracked `.cargo/config.toml` `[env]` section applies host-wide, not only on the Windows gnullvm host target: it sets `CC`, `CXX`, `CMAKE_GENERATOR=Ninja`, `BORING_BSSL_RUST_CPPLIB=c++`, `LIBCLANG_PATH`, the target-suffixed `CC_x86_64_pc_windows_gnullvm`, `CXX_x86_64_pc_windows_gnullvm`, and `AR_x86_64_pc_windows_gnullvm` clang paths, and `BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnullvm=--target=x86_64-pc-windows-gnu` because libclang 22 does not know gnullvm; a non-Windows or non-local checkout that keeps the tracked file must override these values in its environment (external variables win because they are not forced) or remove them from the file, and CI deletes `.cargo/config.toml` before building.
    - A build with `--no-default-features` skips `wreq` and BoringSSL and keeps the `ureq` transport; CI checks it with `cargo check --locked --no-default-features`.
    - `.cargo/config.toml` can replace crates-io with the project `vendor/` directory; CI removes that file and builds from crates.io.
3. **Runtime**
    - `git` on PATH, only for the git tools.
    - The optional `ast-grep` CLI on PATH, only for `file-replace` `mode: "ast"`.
    - The optional `pdftotext` and `magick` programs, only for PDF text and non-web image reads in `file-read`; set `RUST_FS_MCP_PDFTOTEXT` or `RUST_FS_MCP_MAGICK` to an absolute path, or leave them on PATH.
    - Every external program runs without a shell, with each path passed as one argv item.

### 2. Host Build

1. **Output**
    - The binary lands at `target/release/rust-fs-mcp` (`rust-fs-mcp.exe` on Windows).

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
    - The ancestor walk ignores `safe.directory` ownership checks and `core.worktree`; such repositories fail on the following git command, not at toplevel resolution.
2. **Web**
    - There is no browser or CDP tier yet (deferred), so JavaScript-rendered (client-side) pages cannot be fetched.
    - Browser emulation reduces bot detection but does not guarantee access to every site or bypass CAPTCHAs.
3. **ast-grep**
    - `file-replace` `mode: "ast"` needs the `ast-grep` CLI (validated with 0.51.1), found as ast-grep lookup describes; without it the mode returns an install-guidance error, and every other tool is unaffected.
    - The server never falls back to `sg`, which is an unrelated command on Linux.
    - `ast-grep` parses UTF-8 only, so `mode: "ast"` accepts UTF-8 without BOM only.
    - Rust macro arguments such as `assert!` and `format!` are token trees, so patterns do not match inside them.
4. **fancy-regex**
    - Each fancy-regex item in `fs-search` or `file-replace` runs in a worker process, which costs about 3 ms per item with the warm standby worker (measured 2026-11-11: 8.6 ms against 5.6 ms without look-around); other calls never spawn one.
    - After the first fancy-regex job the server keeps one idle standby worker: the next job takes it and a replacement starts, so at most one idles.
    - On Windows the worker starts with `DETACHED_PROCESS`, so no console host starts per worker.
5. **Time zones**
    - On Windows an IANA name in `TZ` needs ICU (Windows 10 1703 or later); without it a `path-find` date without an offset errors instead of falling back to UTC.
6. **MCP surface**
    - MCP resources and resource templates return empty lists; the project focuses on tools.
7. **MySQL**
    - `mysql-query` connects over plain TCP without TLS, so use it only on a trusted network.
    - The read-only gate is defense in depth; the database account should itself be read-only.
    - Authentication covers `mysql_native_password` and `caching_sha2_password` only, and `password_dpapi` works on Windows only.
8. **Redis**
    - `redis-command` connects over plain TCP without TLS, so use it only on a trusted network.
    - It reaches only the config.toml targets, and the gate blocks server-changing commands, Lua scripting, and streaming; it does not make the tool read-only, so writes and deletes apply at once.
    - Only RESP2 is spoken, with no `HELLO`, and cluster redirects are returned, not followed.
9. **SQLite**
    - `sqlite-query` has no statement gate; `readOnly: true` is the only read-only switch, and a path is reachable whenever the process user can open it.
    - Extension loading and `sqlite3` shell dot-commands are unavailable, and `file:` URIs are rejected.

---

## Development

### 1. Checks

1. **CI checks**
    - These are the checks CI runs on every push.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

2. **Targets**
    - CI runs clippy, build, and tests on `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-apple-darwin`, each on its native runner.
    - Each target job uses the runner's `git` and installs the other BoringSSL prerequisites (`cmake`, `ninja`, `perl`, `clang` with libclang and `LIBCLANG_PATH`, `nasm`), then runs `cargo check --locked --no-default-features` before the build, so the `ureq`-only build is checked too.
    - A separate MSRV job runs `cargo check --locked --all-targets` on Rust 1.98.0.
    - The MSRV check and `cargo clippy --all-targets -- -D warnings` for x86_64 and aarch64 on Linux, macOS, and Windows MSVC were verified before the Rust 1.98 and wreq change and are not yet re-verified for the new dependency set; the non-host targets were checked without linking.

### 2. Tests

1. **Test coverage**
    - Unit tests cover core behavior inside each module.
    - `tests/tool_matrix.rs` calls all always-listed catalog tools through dispatch (26, plus `proc-list` on Windows), so the catalog and the dispatcher stay aligned, and checks that `mysql-query` and `redis-command` without their config.toml sections return enable-guidance errors.
    - The MySQL client unit tests run against a test-only loopback server, so they need no database; the Redis client tests do the same with a test-only loopback Redis server.
    - With the `ast-grep` CLI on PATH it runs the `file-replace` `mode: "ast"` rewrite test; without it the rewrite test is skipped.
    - `tests/isolation.rs` drives the real stdio server: a runaway fancy-regex search or replace is killed on time while the same server keeps answering, a crashed worker fails only its item, worker results match the in-process engine, only fancy items spawn a worker, and a worker exits when its parent goes away or its budget passes.
    - It also checks that the idle standby worker serves the next job, is killed at its job's timeout, and exits with its server.
2. **Test isolation**
    - `.cargo/config.toml` sets `RUST_FS_MCP_CONFIG=none` and clears the output-budget variables, so `cargo test` ignores your personal config.
3. **Benchmarks**
    - `bench/results/` keeps benchmark result snapshots; the benchmark scripts are not part of the repository.

---

## License

1. **Apache-2.0**
    - See [LICENSE.md](LICENSE.md).
