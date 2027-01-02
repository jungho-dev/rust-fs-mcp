# rust-fs-mcp Routing Guide for Codex

## Purpose

1. **Scope**
    - The routing guide Codex loads so the agent prefers `rust-fs-mcp` tools over shell commands for file, search, git, and web work.
    - It covers only the routes the server provides; build, test, and runtime work stays on the shell.
2. **Tool names**
    - Server tool names are hyphenated (`read-whole-files`), and this guide uses those short names.
    - The Codex source (`codex-rs/codex-mcp`) replaces every character outside `A-Z`, `a-z`, `0-9`, and `_` with `_` in model-visible MCP names and places the tools under an `mcp__<server>__` namespace.
    - A server registered as `rust-fs-mcp` therefore exposes `read-whole-files` as `mcp__rust_fs_mcp__read_whole_files`.
    - The Codex docs do not state this format; check the names Codex shows for the server if a build omits the `mcp__` prefix.
3. **Supported hosts**
    - `rust-fs-mcp` supports only five MCP hosts: Claude Code, OpenAI Codex, GitHub Copilot (VS Code agent mode and Copilot CLI), Gemini CLI, and OpenCode.
    - Each host has its own guide under `docs/<agent>/FS.md`; other MCP clients may connect but are not supported.

---

## Setup

### 1. Register With The CLI

1. **codex mcp add**
    - Everything after `--` is the stdio server command; the server takes no arguments, so the command is the absolute binary path.
    - `codex mcp list` shows the configured servers.

```bash
codex mcp add rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

### 2. Register With config.toml

1. **Config file**
    - Codex reads MCP servers from `[mcp_servers.<server-name>]` tables in `~/.codex/config.toml`, or in `.codex/config.toml` for a trusted project.
    - The ChatGPT desktop app, Codex CLI, and IDE extension share this configuration.
    - On Windows, point `command` to `rust-fs-mcp.exe` and use forward slashes.
    - Config invariant: `rust-fs-mcp` MUST run its `.exe` directly from config `command` with empty `args` and NO proxy (Codex loses a server whose direct child exits).

```toml
[mcp_servers.rust-fs-mcp]
command = "/absolute/path/to/rust-fs-mcp"
```

### 3. Load This Guide

1. **Instruction file**
    - Codex reads `AGENTS.md` before doing any work: `~/.codex/AGENTS.md` (or `AGENTS.override.md`) globally, then one file per directory from the project root down to the working directory.
    - Codex documents no import syntax for `AGENTS.md`, so paste the sections of this file into `AGENTS.md` instead of linking to it.
    - Codex includes at most one instruction file per directory, so listing `FS.md` in `project_doc_fallback_filenames` does not load it next to an existing `AGENTS.md`.
    - Combined instruction files stop at `project_doc_max_bytes` (32 KiB by default).

---

## Native Tools

1. **Replaced by rust-fs-mcp**
    - Shell reads through `exec_command` (`cat`, `head`, `sed -n`): `read-whole-files` or `read-file-lines`.
    - Shell listing and search (`ls`, `rg`, `grep`): `show-folder-tree`, `get-path-info`, or `search-file-contents`.
    - Shell name discovery (`find`, `fd`): `find-paths-by-attributes`.
    - Shell replace and compare (`sd`, `diff`): `replace-pattern-in-files` or `compare-two-files`.
    - Shell git (`git status`, `git diff`, `git show`, `git add`, `git commit`): the matching git tool.
    - Shell downloads (`curl`, `wget`) for a URL body or file: `fetch-page-text` or `download-url-to-file`.
    - Shell file metadata and process checks through `exec_command` (`wc -l`, `file`, `sha256sum`, `tasklist`): `get-path-info` or `list-processes`.
    - Shell `sqlite3` through `exec_command`: `run-sqlite-sql`.
    - `web_search` for search-engine queries: `search-web`.
2. **Native stays preferred**
    - `apply_patch` for targeted manual edits and deliberate full rewrites.
    - `view_image` for opening local images.
    - `exec_command` for build, test, runtime, package, network, or CLI behavior outside these routes.
3. **Native as fallback**
    - Shell reads, listing, and search through `exec_command` only when the matching `rust-fs-mcp` call errors or lacks the capability.
    - `web_search` only when `search-web` errors on every engine.

---

## Routing

1. **Read**
    - File read, single or many: `read-whole-files` with `paths[]` or `items[]`.
    - Line-range read: `read-file-lines` with `start_line` and `line_count`; the last N lines: `tail_lines`, which returns real line numbers plus `totalLines` and cannot be combined with a `start_line` above 1.
    - Image or PDF: `read-whole-files`; png, jpg, gif, and webp return as image blocks, avif, heic, heif, bmp, tif, tiff, ico, and jxl are converted to webp through `magick` (fit within 2000x2000), a png, jpg, gif, or webp over 5 MB is shrunk the same way, a photographic png or lossless webp over 300 KB goes out as a quality 90 copy whose item line says `lossy copy of N bytes` (text and UI pictures stay lossless; measure colours on the file itself), and a PDF returns its `pdftotext` text, with `items[].pages` (`"N"` or `"N-M"`) picking pages. For a png, jpg, gif, or webp name the file's bytes decide the type, and a file that only has such a name is read as text or binary. A PDF address works the same way with `isUrl: true` in the `items[]` entry.
    - Line count, CRLF and LF counts, final newline, encoding, or SHA-256 of a file: `get-path-info` with `lines: true` or `hash: "sha256"`, which also marks a binary file with `binary: true`; across a tree (`find | xargs wc -l`), `find-paths-by-attributes` with `lines: true` or `sortBy: "lines"`.
    - Metadata or existence probe: `get-path-info`, or `read-whole-files` with `allowMissing: true`.
    - Encoding: reads and edits decode UTF-16 (BOM) and EUC-KR/CP949 files automatically, and edits write back in the original encoding; an edit with a character that encoding cannot hold is refused, and the error names the character.
2. **Edit and write**
    - Targeted manual edit or deliberate full rewrite: `apply_patch`.
    - Generated or batched write: `write-file`, with no prior read; `mode: "append"` keeps the file's encoding and line endings; a rewrite writes UTF-8, keeps CRLF line endings, and says when it changed either one.
    - Batched exact replacement: `replace-text-block`, with no prior read; `replace_all: true` replaces every match, and a not-found error names the nearest text and, when one place is clearly meant, ends with a ready retry to follow instead of a reread.
    - Known 1-based line edit: `edit-lines-by-number`.
    - Regex or literal replace across files, capture groups (`$1`, `${name}`), or a batch replace that keeps the file encoding: `replace-pattern-in-files`.
    - `replace-pattern-in-files` validates every item before writing, so one failing item writes nothing; `expectedReplacements` guards the match count.
    - `replace-pattern-in-files` matches case-sensitively unless `ignoreCase: true`, unlike the smart-case `search-file-contents`.
    - Preview before writing: `dryRun: true` on `replace-text-block`, `edit-lines-by-number`, or `replace-pattern-in-files` returns the unified diff and writes nothing.
3. **Paths and directories**
    - Copy, move, or remove: `copy-path`, `move-path`, `delete-path-permanently`; copying or removing a directory needs `recursive: true`, while `move-path` needs no `recursive` and replaces an existing destination only with `force: true`, a non-empty directory never; `copy-path` with `force: true` onto an existing directory merges into it.
    - Directory list or create: `show-folder-tree`, `create-folder`; `show-folder-tree` shows a link as `name@` and does not enter it, and names a subfolder it cannot read in a closing `[not listed: ...]` line, with the rest still listed.
    - Name or metadata discovery (name regex or glob, extension, size, modification time, type): `find-paths-by-attributes`; a `glob` name matches at any depth, and a `glob` with `/`, or a regex `pattern` that cannot match without `/`, matches the root-relative path.
4. **Search**
    - Text or regex search, single or batched, including code identifiers: `search-file-contents`.
    - `search-file-contents` treats CRLF and LF files alike: `^` and `$` match at line edges in both, and `\r` or `\r$` finds CRLF lines, but with `multiline: true` write `\r\n` instead of `\r$`; a pattern that needs `\n` is an error without it.
    - `search-file-contents` skips junction directories; search the real path instead, and pass `followLinks: true` to `find-paths-by-attributes` when the tree sits behind a junction or symlink.
    - `outputMode` of a `search-file-contents` item answers like `rg -l` (`files_with_matches`), `rg -c` (`count`), or `rg -o` (`only_matching`), and `invertMatch: true` like `rg -v`; use them instead of a shell search.
    - `afterLines` and `beforeLines` of a `search-file-contents` item set the context of one side, like `rg -A` and `rg -B`, so a function body comes with its match and needs no second read.
    - `root` names one absolute folder for a call of the read, search, edit, write, and `get-path-info` tools, `replace-pattern-in-files` excepted; the relative paths of its items are joined to it, so a long folder path is sent once.
    - `search-file-contents` `totalCount` counts matched lines, never headings or context lines, but files with `files_with_matches` and matched parts with `only_matching`; when a result is cut it is still the full count, and `totalAtLeast: true` marks a lower bound.
    - `search-file-contents` heads each file with its path below the searched folder (`./src/main.rs`), and a search in one file has no heading: join that path to the searched folder, or send the folder as `root`, before you read or edit the file.
    - A bracketed line above the `search-file-contents` matches names what was not searched and the option that includes it; read it before you conclude that a text is absent.
    - When a code graph is available, structural questions (symbols, callers, dependencies) go to the graph first, and `search-file-contents` serves text checks.
    - Structural rewrite by syntax pattern (`$VAR`, `$$$ARGS`): `replace-pattern-in-files` `mode: "ast"`, previewed with `dryRun: true`.
5. **Git**
    - `show-git-status`, `show-git-diff`, `show-git-revision`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`.
    - Names in `paths`, `filesToStage`, and `filePath` are relative to the `path` you pass, not to the repository root; without `paths`, `stage-git-changes` stages everything under `path` (`paths: []` is refused, and an ignored file needs `force: true`), and `show-git-diff` covers the whole repository.
    - Two local files, or a file against inline text, without git: `compare-two-files`; `show-git-diff` stays the route for repository revisions.
    - `show-git-diff` and `show-git-revision` decode EUC-KR/CP949 file contents, so encode the patch of such a file back to EUC-KR before `git apply`.
6. **Web**
    - Search-engine query, single or batch (`queries[]`): `search-web`; `auto` asks Yandex, DuckDuckGo, Seznam, and Google in turn until one has hits; `fetchTop: N` (max 5) adds readable text of the top N hits, replacing a follow-up `fetch-page-text` round.
    - `search-web` options: `maxResults` (default 10, max 20), `engine` (`auto`, `google`, `duckduckgo`, `yandex`, `seznam`), `lang`, `fetchChars` (default 3000 per page), `timeoutMs` (default 15000); Google operators such as `site:` work inside `query`.
    - URL fetch, single or batch: `fetch-page-text`; a PDF returns its page text through `pdftotext`, while another binary, or a PDF without readable text, is an error there, so use `download-url-to-file`, then `read-whole-files`.
    - Held HTML to text, markdown, links, or readability: `convert-html-to-text`.
    - URL download to a file: `download-url-to-file`.
7. **Database**
    - Read-only MySQL query, one statement per call: `query-mysql-readonly`; the tool appears only when the server's config.toml has a `[mysql]` section with `host` and `user`.
    - Read the schema first (`SHOW`, `DESCRIBE`, `information_schema` filtered by `TABLE_SCHEMA` and `TABLE_NAME`) before any `SELECT`, and put a small `LIMIT` on every `SELECT`.
    - On a shared database, add no load or trace: run plain `EXPLAIN` (never `EXPLAIN ANALYZE`) before an unfamiliar query, keep data reads to one small `SELECT` with an explicit small `LIMIT` whose plan is `const`, `eq_ref`, `ref`, or a narrow `range`, and never run `ALL` or `index` scans, unindexed `COUNT` / `GROUP BY` / `ORDER BY` / `DISTINCT`, large joins, derived tables, or locking reads; when the cost is unclear, do not run the query - answer from the schema and source, or show the SQL and ask.
    - Local SQLite file or `:memory:`, any SQL (read, write, delete, DDL, `PRAGMA`, multi-statement scripts): `run-sqlite-sql` with `path` and `sql` or `sql_path`; it is always listed, and writes apply at once with no statement gate.
    - `readOnly: true` for read-only work and for a database another process writes, `transaction: true` for all-or-nothing writes, `create: true` for a new file, `params` or `namedParams` instead of quoting; each call opens its own connection, so `BEGIN` and `COMMIT` sit in one call; read the schema through `sqlite_schema` and `PRAGMA` (no extensions or dot-commands).
    - Redis commands on a config.toml target: `run-redis-command` with `commands` as 1 to 100 argv arrays and `target` when several are set; it appears only when config.toml has a `[redis]` or `[redis.<name>]` section with `host`, and no call reaches another host or port.
    - Writes and deletes apply at once, so read first; use `SCAN` with `scanAll: true` instead of `KEYS` and `db` instead of `SELECT`; Lua scripting, `SUBSCRIBE`/`MONITOR`, `AUTH`/`HELLO`, and server-changing commands are rejected. A `scanAll` line with a `note` lost entries that no later cursor returns: do what the `note` says before you call the scan complete.
8. **Processes**
    - Windows process list, with an optional case-insensitive `name` glob and exact `pids`: `list-processes`; it is listed on Windows only, and no match returns `0 processes`, not an error; the first text line is `N of M processes`, so when N is smaller, narrow the call or raise `maxResults` as that line says.
9. **Large payloads**
    - Large read-only arguments: `*_path` or `args_path` indirection.
    - `tools/list` leaves out rarely sent keys, and every call still accepts them: `args_path`, the `_offset` and `_length` keys of a payload file, `isUrl` in a `read-whole-files` entry, and per-entry `engine`, `lang`, `fetchTop`, `timeoutMs`, `userAgent`, or `fallback` of the web tools.
    - Large write or edit payloads: an inline target plus `content_path`, `old_string_path`, `new_string_path`, `pattern_path`, or `replacement_path`.

---

## Rules

1. **Paths and batching**
    - Use absolute paths; relative paths resolve against the server working directory.
    - If a path was not listed or read this session, locate it with `find-paths-by-attributes` first; never guess the repository layout; a `Path does not exist` error of the file, path, search, and git tools names the nearest folder and the closest names, so correct the path from it.
    - Batch two or more same-kind operations into one `items[]` or `paths[]` call; run independent calls of different kinds in parallel.
    - Keep read batches near 3-8 files per call and split larger sets.
    - One wrong key or value stops the whole call before anything runs (`Nothing ran: ...`): correct what the error names and send the full call again.
    - Prefer `rust-fs-mcp` even for a single operation for git status and diff, directory listing or probing, path discovery, and multi-file existence probes.
2. **Read size**
    - Read a large file by the needed range only: locate the span with `search-file-contents`, then read it with `read-file-lines`.
    - Read a whole file only when the decision depends on its structure; probe an unknown size with `get-path-info` first and read by range above about 40 KB unless the whole is needed.
    - Do not reread a file already in context, or only to confirm an edit.
    - Oversized results are truncated per item, never rejected.
    - Only a response line over 15 MiB, such as many large images in one call, comes back as an error; split that call.
    - A truncated item ends with `next: offset=N`, `next: offset=N or start_line=M`, or `next: start_line=N`; continue from there instead of rereading, and use `start_line` with `read-file-lines`. `offset` counts characters, not bytes; an `offset` past the end is answered with the character count.
    - A crowded batch lists its `failed items:` and marks the successes it leaves out as `not shown`: read only those again, and never repeat a write that succeeded.
    - Use `allowMissing: true` when probing possibly missing paths.
    - Probe existence with `get-path-info` or `allowMissing: true`, not a trailing shell `ls` or `rg` probe: a no-match probe exits non-zero and reads as a failed command.
3. **Write targets**
    - Keep every write or edit target inline, including each `replace-pattern-in-files` item's `file_path`.
    - Reserve top-level `args_path` for read-only calls, because a write target hidden in a file cannot be checked by host-side guards.
4. **Sources and git**
    - Prefer source files over generated, cached, vendor, build, log, backup, or temp artifacts.
    - Commit only when the user asks.
5. **Command output**
    - Filter command output only when a derived answer suffices (a count, an exit status, one line); keep the full output of builds, tests, and logs under diagnosis, and rerun unfiltered when a filter could hide the decisive line.

---

## Fallback

1. **Conditions**
    - Fall back only when the corrected preferred call still errors or the capability is absent.
    - State the fallback reason briefly, then return to the preferred route for later file work.
    - Use shell git only when the matching MCP git operation is unavailable.

---

## Host Limits

1. **Timeouts**
    - `startup_timeout_sec` defaults to 30 seconds and `tool_timeout_sec` to 300 seconds per server (Codex 0.180.0); raise `tool_timeout_sec` for long batched searches or downloads.
2. **Approval**
    - `default_tools_approval_mode` sets the default approval for this server's tools: `auto`, `prompt`, `writes`, or `approve`.
    - `writes` prompts only for tools not marked read-only; the server marks `read-whole-files`, `read-file-lines`, `show-folder-tree`, `search-file-contents`, `find-paths-by-attributes`, `get-path-info`, `compare-two-files`, `show-git-status`, `show-git-diff`, `show-git-revision`, `search-web`, `fetch-page-text`, `convert-html-to-text`, `list-processes`, and `query-mysql-readonly` with `readOnlyHint: true`.
    - `tools.<tool>.approval_mode` overrides one tool.
3. **Tool selection and output**
    - `enabled_tools` is an allow list and `disabled_tools` a deny list applied after it.
    - `tools.<tool>.output_token_limit` sets a token budget for one tool's output.
4. **Result shape**
    - The server matches the `initialize` client name `codex-mcp-client` (recorded from Codex 0.166.0) and returns each result as one plain `content` text block with no `structuredContent`, so the body and images reach the model.
    - Codex results keep the default 30,000-byte budget. Codex 0.180.0 itself cuts an MCP result at about 48,000 bytes unless `output_token_limit` says otherwise, so the server budget cuts first.
    - Continue a truncated item from its `next:` marker instead of widening the call.
    - The server sends no `instructions`; usage lives in `docs/codex/FS.md`.
    - A `read-whole-files` image arrives as an image block after the text block.
    - An explicit `compress` or `max_bytes` in the server's config.toml overrides these defaults.

---

## Known Cost

1. **Git**
    - Multi-revision `show-git-revision` is efficient with `objects[]` and `stat: true`.
    - Use `show-git-diff` with `nameOnly` for changed-file lists.
    - Each git command is stopped after 120 seconds, commit hooks included; run a commit whose hooks take longer through the shell.
2. **Web**
    - `fetch-page-text` opens a client-rendered (SPA) page only when the server's config.toml has `browser = true` under `[web]` (default false), a Chromium-based browser is installed, and no `[web] proxy` is set; no tool clicks, types, logs in, or passes a CAPTCHA.
    - A `[note: ...]` line in a `fetch-page-text` result marks a nearly empty page that could not be completed; follow the next step it names instead of treating the text as the page.
    - Web tools use the `wreq` transport by default: it imitates Chrome 149 (`profile` under `[web]` picks 149 or 148), keeps cookies in memory, and spends one `timeoutMs` budget on all redirects and retries. `transport = "ureq"` under `[web]`, or a `--no-default-features` build, uses a plain client instead.
    - A `userAgent` of Chrome 148 or 149, or of Safari 26 on a Mac, gets the headers and TLS behavior of that browser; any other one is sent without the `Sec-Ch-Ua*` client hints.
    - A bare HTTP 403 without a bot challenge is asked once more as the other Chrome version (`identity_retry` under `[web]`); a custom `userAgent` and `download-url-to-file` skip that retry.
    - `maxBytes` counts decompressed bytes. With `[web] proxy`, requests go through the proxy except to `localhost`, `127.0.0.1`, and `::1`, and addresses that are not public stay refused.
    - `search-web` reads every engine through an unofficial route that can change; the result names the engine that answered and why earlier ones did not, and `auto` skips an engine that refused for 5 minutes.
    - A host that drops connections fails within seconds with `connect timed out (host unreachable from this network)`, and at once for 5 minutes after a second check in the background also timed out: use another source. Only a `timeoutMs` above the tool's default dials such a host again.
    - `fetch-page-text` names a bot challenge or a redirect to a login page in its error; with `fallback` (default true) it retries these, HTTP 403, 429, or 503, or a redirect loop with a second client identity, then with `[web] browser = true` in an installed Chromium-based browser (headless, empty profile), then through a Wayback Machine snapshot that can be outdated, and the result names the source.
    - Reddit and other sites that answer with a JavaScript check need `browser = true` under `[web]` in the server's config.toml; when an error says that the browser is off, tell the user about that setting.
    - Refusals are remembered for 5 minutes. The page's own address is still asked first, but when it refuses again, the Wayback Machine goes before the other steps, and when it had no copy either, the call fails without them. After two refused pages without a readable answer, the Wayback Machine goes first for the whole host. A `timeoutMs` raised to the value the error names tries every step again.
    - `download-url-to-file`, `fetchTop`, and `read-whole-files` with `isUrl` report a redirect to a login page as an error and run no fallback.
    - Set `fallback: false` when no other service may see the URL; a refused URL with credentials or a token-like query key is not sent to the Wayback Machine, but a secret inside the URL path is not recognized.
3. **Structural rewrite**
    - `replace-pattern-in-files` `mode: "ast"` needs the `ast-grep` CLI; without it the mode returns an install-guidance error, and every other tool keeps working.
    - The server looks for `ast-grep` in `RUST_FS_MCP_AST_GREP` (absolute, or relative to the server working directory), then on Windows in the server executable folder, `System32`, and the Windows folder, then in absolute `PATH` entries, and last in the native executable of an npm `@ast-grep/cli` install beside its `ast-grep.cmd` shim.
    - A `.cmd`, `.bat`, or `.ps1` wrapper set in `RUST_FS_MCP_AST_GREP` resolves to the npm native executable or errors, and `sg` is never used as a fallback.
    - `ast-grep` parses UTF-8 only, so `mode: "ast"` accepts only UTF-8 files without BOM; `lang` applies whatever the extension is, and a file that does not parse as `lang` is refused.
    - Rust macro arguments such as `assert!` and `format!` are token trees, so `mode: "ast"` patterns do not match inside them.
    - A `mode: "ast"` timeout or an `ast-grep` output over the pipe cap refuses the whole rewrite, so nothing is applied.
4. **fancy-regex**
    - `search-file-contents` and `replace-pattern-in-files` regex mode switch to fancy-regex for look-around and backreferences, and each such item runs in a kill-able worker process; with the warm standby worker that adds about 3 ms (measured 2026-11-11: 8.6 ms against 5.6 ms without look-around), and other calls never spawn it.
    - The worker stops at `timeout_ms` (`replace-pattern-in-files`, default 25000) or `timeout_ms` + 1 s (`search-file-contents`); a kill or worker crash fails that item, nothing is written, and the server keeps running.
    - An invalid `search-file-contents` regex, including a fancy-regex syntax error, falls back to a literal search; `replace-pattern-in-files` errors instead.
5. **find-paths-by-attributes dates**
    - `changedWithin` and `changedBefore` dates without an offset are local time like `fd`; `TZ` is honored, and an IANA name in `TZ` needs ICU on Windows 10 1703+.
    - `details` still prints modification times in UTC RFC 3339.
6. **Image and PDF conversion**
    - `read-whole-files` converts non-web images through `magick`, and `read-whole-files`, `fetch-page-text`, and `fetchTop` read PDF text through `pdftotext`; the server finds each in `RUST_FS_MCP_MAGICK` or `RUST_FS_MCP_PDFTOTEXT` (an absolute path), then in absolute `PATH` entries.
    - Without `magick`, a png, jpg, gif, or webp goes out unchanged and a non-web format returns an error; without `pdftotext`, a PDF read returns an error; every other tool keeps working, and each program runs without a shell, with the file path as one argv item.
7. **Database**
    - `run-sqlite-sql` opens its own connection per call, so `BEGIN` and `COMMIT` sit in one call; `maxRows` defaults to 1000 (cap 10000) and `timeout_ms` to 30000 (cap 600000), and there is no statement gate.
    - `readOnly: true` opens the file read-only, so SQLite refuses every write to it; `VACUUM` (including `VACUUM INTO`, which would write a new file) is refused, while TEMP tables and query-form `PRAGMA`s still work.
    - `run-redis-command` runs calls one at a time under one global lock.
    - A Redis reply past 64 MiB stops the batch, closes the connection, and leaves later commands unsent.

---

## Host Docs

1. **Codex**
    - MCP setup and `config.toml` server options: <https://developers.openai.com/codex/mcp>
    - `AGENTS.md` discovery: <https://developers.openai.com/codex/guides/agents-md>
    - Configuration reference: <https://developers.openai.com/codex/config-reference>
