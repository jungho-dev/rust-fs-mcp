# rust-fs-mcp Routing Guide for Claude Code

## Purpose

1. **Scope**
    - The routing guide Claude Code loads so the agent prefers `rust-fs-mcp` tools over its built-in tools for file, search, git, and web work.
    - It covers only the routes the server provides; build, test, and runtime work stays on the shell.
2. **Tool names**
    - Server tool names are hyphenated (`fs-read`), and this guide uses those short names.
    - Claude Code calls an MCP tool as `mcp__<server>__<tool>`, so a server registered as `rust-fs-mcp` exposes `mcp__rust-fs-mcp__fs-read`.
    - Claude Code turns characters such as `.` or spaces in a server name into `_`; `rust-fs-mcp` keeps its hyphens.
3. **Supported hosts**
    - `rust-fs-mcp` supports only five MCP hosts: Claude Code, OpenAI Codex, GitHub Copilot (VS Code agent mode and Copilot CLI), Gemini CLI, and OpenCode.
    - Each host has its own guide under `docs/<agent>/FS.md`; other MCP clients may connect but are not supported.

---

## Setup

### 1. Register With The CLI

1. **claude mcp add**
    - Everything after `--` is the server command; the server takes no arguments, so the command is the absolute binary path.
    - `--scope` picks where the entry lives: `local` (default, current project, `~/.claude.json`), `project` (shared `.mcp.json` at the project root), or `user` (every project, `~/.claude.json`).

```bash
claude mcp add --scope user rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

### 2. Register With .mcp.json

1. **Project file**
    - A project-scoped server sits under `mcpServers` in `.mcp.json` at the project root, and Claude Code waits for your approval before it starts a server from that file.
    - On Windows, point `command` to `rust-fs-mcp.exe` and use forward slashes or escaped backslashes.
    - Config invariant: `rust-fs-mcp` MUST run its `.exe` directly from config `command` with empty `args` and NO proxy (Claude Code loses a server whose direct child exits).

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 3. Load This Guide

1. **Instruction file**
    - Claude Code reads the project `CLAUDE.md` and the user file `~/.claude/CLAUDE.md`; since 2.1.277 it can also read a project's `AGENTS.md` when there is no `CLAUDE.md`.
    - Copy this file next to `CLAUDE.md` and import it with an `@FS.md` line, or paste its sections into `CLAUDE.md` directly.
    - A relative import path resolves from the file that holds the import, not from the working directory.
    - A project `CLAUDE.md` import that resolves outside the working directory shows a one-time approval dialog; imports in `~/.claude/CLAUDE.md` load without it.

```markdown
# CLAUDE.md

@FS.md
```

---

## Native Tools

1. **Replaced by rust-fs-mcp**
    - `Read`: `fs-read` for whole files and batches, images and PDF included, `fs-lines` for line ranges and the last N lines (`tail_lines`).
    - `Edit`: `fs-edit` for exact replacements; `Write`: `fs-write` for new files and full rewrites; neither needs a prior read.
    - `Grep`: `fs-search`.
    - `Glob`: `fs-find` for name, glob, extension, size, or modification-time discovery, `fs-tree` with `depth` for directory listing, and `fs-info` for existence probes.
    - `Bash` running `git status`, `git diff`, `git show`, `git add`, or `git commit`: `git-status`, `git-diff`, `git-show`, `git-add`, `git-commit`.
    - `Bash` running `cat`, `ls`, `find`, or `grep` for file work: the matching read, list, find, or search tool.
    - `Bash` running `head`, `tail`, `sed -n`, `wc -l`, `file`, `sha256sum`, `mkdir -p`, `cp`, `mv`, `rm`, a heredoc write, or `tasklist`: `fs-lines`, `fs-info`, `fs-mkdir`, `fs-copy`, `fs-move`, `fs-delete`, `fs-write`, or `os-processes`.
    - `Bash` running `fd`, `sd`, or `diff` for file work: `fs-find`, `fs-replace`, or `fs-diff`.
    - `Bash` running `sqlite3` or `redis-cli`: `db-sqlite` or `db-redis`.
    - `WebSearch`: `web-search`.
    - On macOS, Linux, and WSL, Claude Code leaves `Grep` and `Glob` out of the default tool set and searches with `find` and `grep` through `Bash`; route those searches to `fs-search`, `fs-find`, and `fs-tree` as well.
2. **Native stays preferred**
    - `NotebookEdit` for Jupyter notebook cells.
    - `WebFetch` when a page-specific answer is enough.
    - `Bash` or `PowerShell` for build, test, runtime, package, network, or CLI behavior outside these routes.
3. **Native as fallback**
    - `Read`, `Edit`, `Write`, and `Grep` only when the matching `rust-fs-mcp` call errors or lacks the capability.
    - `Glob` for name-pattern discovery only when `fs-find` errors.
    - `WebSearch` only when `web-search` errors on every engine.

---

## Routing

1. **Read**
    - File read, single or many: `fs-read` with `paths[]` or `items[]`.
    - Line-range read: `fs-lines` with `start_line` and `line_count`; the last N lines: `tail_lines`, which returns real line numbers plus `totalLines` and cannot be combined with a `start_line` above 1.
    - Image or PDF: `fs-read`; png, jpg, gif, and webp return as image blocks, avif, heic, heif, bmp, tif, tiff, ico, and jxl are converted to webp through `magick` (fit within 2000x2000), a png, jpg, gif, or webp over 5 MB is shrunk the same way, a photographic png or lossless webp over 300 KB goes out as a quality 90 copy whose item line says `lossy copy of N bytes` (text and UI pictures stay lossless; measure colours on the file itself), and a PDF returns its `pdftotext` text, with `items[].pages` (`"N"` or `"N-M"`) picking pages. For a png, jpg, gif, or webp name the file's bytes decide the type, and a file that only has such a name is read as text or binary. A PDF address works the same way with `isUrl: true` in the `items[]` entry.
    - Line count, CRLF and LF counts, final newline, encoding, or SHA-256 of a file: `fs-info` with `lines: true` or `hash: "sha256"`, which also marks a binary file with `binary: true`; across a tree (`find | xargs wc -l`), `fs-find` with `lines: true` or `sortBy: "lines"`.
    - Metadata or existence probe: `fs-info`, or `fs-read` with `allowMissing: true`.
    - Encoding: reads and edits decode UTF-16 (BOM) and EUC-KR/CP949 files automatically, and edits write back in the original encoding; an edit with a character that encoding cannot hold is refused, and the error names the character.
2. **Edit and write**
    - File creation, full rewrite, or generated or batched write: `fs-write`, with no prior read; `mode: "append"` keeps the file's encoding and line endings; a rewrite writes UTF-8, keeps CRLF line endings, and says when it changed either one.
    - Targeted or batched exact replacement: `fs-edit`, with no prior read; `replace_all: true` replaces every match, and a not-found error names the nearest text and, when one place is clearly meant, ends with a ready retry to follow instead of a reread.
    - Known 1-based line edit: `fs-edit-lines`.
    - Regex or literal replace across files, capture groups (`$1`, `${name}`), or a batch replace that keeps the file encoding: `fs-replace`.
    - `fs-replace` validates every item before writing, so one failing item writes nothing; `expectedReplacements` guards the match count.
    - `fs-replace` matches case-sensitively unless `ignoreCase: true`, unlike the smart-case `fs-search`.
    - Preview before writing: `dryRun: true` on `fs-edit`, `fs-edit-lines`, or `fs-replace` returns the unified diff and writes nothing.
3. **Paths and directories**
    - Copy, move, or remove: `fs-copy`, `fs-move`, `fs-delete`; copying or removing a directory needs `recursive: true`, while `fs-move` needs no `recursive` and replaces an existing destination only with `force: true`, a non-empty directory never; `fs-copy` with `force: true` onto an existing directory merges into it.
    - Directory list or create: `fs-tree`, `fs-mkdir`; `fs-tree` shows a link as `name@` and does not enter it, and names a subfolder it cannot read in a closing `[not listed: ...]` line, with the rest still listed.
    - Name or metadata discovery (name regex or glob, extension, size, modification time, type): `fs-find`; a `glob` name matches at any depth, and a `glob` with `/`, or a regex `pattern` that cannot match without `/`, matches the root-relative path.
4. **Search**
    - Text or regex search, single or batched, including code identifiers: `fs-search`.
    - `fs-search` treats CRLF and LF files alike: `^` and `$` match at line edges in both, and `\r` or `\r$` finds CRLF lines, but with `multiline: true` write `\r\n` instead of `\r$`; a pattern that needs `\n` is an error without it.
    - `fs-search` skips junction directories; search the real path instead, and pass `followLinks: true` to `fs-find` when the tree sits behind a junction or symlink.
    - `outputMode` of an `fs-search` item answers like `rg -l` (`files_with_matches`), `rg -c` (`count`), or `rg -o` (`only_matching`), and `invertMatch: true` like `rg -v`; use them instead of a shell search.
    - `afterLines` and `beforeLines` of an `fs-search` item set the context of one side, like `rg -A` and `rg -B`, so a function body comes with its match and needs no second read.
    - `root` names one absolute folder for a call of the read, search, edit, write, and `fs-info` tools, `fs-replace` excepted; the relative paths of its items are joined to it, so a long folder path is sent once.
    - `fs-search` `totalCount` counts matched lines, never headings or context lines, but files with `files_with_matches` and matched parts with `only_matching`; when a result is cut it is still the full count, and `totalAtLeast: true` marks a lower bound.
    - `fs-search` heads each file with its path below the searched folder (`./src/main.rs`), and a search in one file has no heading: join that path to the searched folder, or send the folder as `root`, before you read or edit the file.
    - A bracketed line above the `fs-search` matches names what was not searched and the option that includes it; read it before you conclude that a text is absent.
    - When a code graph or `LSP` is available, structural questions (symbols, callers, dependencies) go there first, and `fs-search` serves text checks.
    - Structural rewrite by syntax pattern (`$VAR`, `$$$ARGS`): `fs-replace` `mode: "ast"`, previewed with `dryRun: true`.
5. **Git**
    - `git-status`, `git-diff`, `git-show`, `git-add`, `git-commit`, `git-amend`.
    - Names in `paths`, `filesToStage`, and `filePath` are relative to the `path` you pass, not to the repository root; without `paths`, `git-add` stages everything under `path` (`paths: []` is refused, and an ignored file needs `force: true`), and `git-diff` covers the whole repository.
    - Two local files, or a file against inline text, without git: `fs-diff`; `git-diff` stays the route for repository revisions.
    - `git-diff` and `git-show` decode EUC-KR/CP949 file contents, so encode the patch of such a file back to EUC-KR before `git apply`.
6. **Web**
    - Search-engine query, single or batch (`queries[]`): `web-search`; `auto` asks Yandex, DuckDuckGo, Seznam, and Google in turn until one has hits; `fetchTop: N` (max 5) adds readable text of the top N hits, replacing a follow-up `web-fetch` round.
    - `web-search` options: `maxResults` (default 10, max 20), `engine` (`auto`, `google`, `duckduckgo`, `yandex`, `seznam`), `lang`, `fetchChars` (default 3000 per page), `timeoutMs` (default 15000); Google operators such as `site:` work inside `query`.
    - URL fetch, single or batch: `web-fetch`; a PDF returns its page text through `pdftotext`, while another binary, or a PDF without readable text, is an error there, so use `web-download`, then `fs-read`.
    - Held HTML to text, markdown, links, or readability: `web-extract`.
    - URL download to a file: `web-download`.
7. **Database**
    - Read-only MySQL query, one statement per call: `db-mysql`; the tool appears only when the server's config.toml has a `[mysql]` section with `host` and `user`.
    - Read the schema first (`SHOW`, `DESCRIBE`, `information_schema` filtered by `TABLE_SCHEMA` and `TABLE_NAME`) before any `SELECT`, and put a small `LIMIT` on every `SELECT`.
    - On a shared database, add no load or trace: run plain `EXPLAIN` (never `EXPLAIN ANALYZE`) before an unfamiliar query, keep data reads to one small `SELECT` with an explicit small `LIMIT` whose plan is `const`, `eq_ref`, `ref`, or a narrow `range`, and never run `ALL` or `index` scans, unindexed `COUNT` / `GROUP BY` / `ORDER BY` / `DISTINCT`, large joins, derived tables, or locking reads; when the cost is unclear, do not run the query - answer from the schema and source, or show the SQL and ask.
    - Local SQLite file or `:memory:`, any SQL (read, write, delete, DDL, `PRAGMA`, multi-statement scripts): `db-sqlite` with `path` and `sql` or `sql_path`; it is always listed, and writes apply at once with no statement gate.
    - `readOnly: true` for read-only work and for a database another process writes, `transaction: true` for all-or-nothing writes, `create: true` for a new file, `params` or `namedParams` instead of quoting; each call opens its own connection, so `BEGIN` and `COMMIT` sit in one call; read the schema through `sqlite_schema` and `PRAGMA` (no extensions or dot-commands).
    - Redis commands on a config.toml target: `db-redis` with `commands` as 1 to 100 argv arrays and `target` when several are set; it appears only when config.toml has a `[redis]` or `[redis.<name>]` section with `host`, and no call reaches another host or port.
    - Writes and deletes apply at once, so read first; use `SCAN` with `scanAll: true` instead of `KEYS` and `db` instead of `SELECT`; Lua scripting, `SUBSCRIBE`/`MONITOR`, `AUTH`/`HELLO`, and server-changing commands are rejected. A `scanAll` line with a `note` lost entries that no later cursor returns: do what the `note` says before you call the scan complete.
8. **Processes**
    - Windows process list, with an optional case-insensitive `name` glob and exact `pids`: `os-processes`; it is listed on Windows only, and no match returns `0 processes`, not an error; the first text line is `N of M processes`, so when N is smaller, narrow the call or raise `maxResults` as that line says.
9. **Large payloads**
    - Large read-only arguments: `*_path` or `args_path` indirection.
    - `tools/list` leaves out rarely sent keys, and every call still accepts them: `args_path`, the `_offset` and `_length` keys of a payload file, `isUrl` in an `fs-read` entry, and per-entry `engine`, `lang`, `fetchTop`, `timeoutMs`, `userAgent`, or `fallback` of the web tools.
    - Large write or edit payloads: an inline target plus `content_path`, `old_string_path`, `new_string_path`, `pattern_path`, or `replacement_path`.

---

## Rules

1. **Paths and batching**
    - Use absolute paths; relative paths resolve against the server working directory.
    - If a path was not listed or read this session, locate it with `fs-find` first; never guess the repository layout; a `Path does not exist` error of the file, path, search, and git tools names the nearest folder and the closest names, so correct the path from it.
    - Batch two or more same-kind operations into one `items[]` or `paths[]` call; run independent calls of different kinds in parallel.
    - Keep read batches near 3-8 files per call and split larger sets.
    - One wrong key or value stops the whole call before anything runs (`Nothing ran: ...`): correct what the error names and send the full call again.
    - Prefer `rust-fs-mcp` even for a single operation for git status and diff, directory listing or probing, path discovery, and multi-file existence probes.
2. **Read size**
    - Read a large file by the needed range only: locate the span with `fs-search`, then read it with `fs-lines`.
    - Read a whole file only when the decision depends on its structure; probe an unknown size with `fs-info` first and read by range above about 40 KB unless the whole is needed.
    - Do not reread a file already in context, or only to confirm an edit.
    - Oversized results are truncated per item, never rejected.
    - Only a response line over 15 MiB, such as many large images in one call, comes back as an error; split that call.
    - A truncated item ends with `next: offset=N`, `next: offset=N or start_line=M`, or `next: start_line=N`; continue from there instead of rereading, and use `start_line` with `fs-lines`. `offset` counts characters, not bytes; an `offset` past the end is answered with the character count.
    - A crowded batch lists its `failed items:` and marks the successes it leaves out as `not shown`: read only those again, and never repeat a write that succeeded.
    - Use `allowMissing: true` when probing possibly missing paths.
3. **Write targets**
    - Keep every write or edit target inline, including each `fs-replace` item's `file_path`.
    - Reserve top-level `args_path` for read-only calls, because a write target hidden in a file cannot be checked by hooks or permission rules.
4. **Sources and git**
    - Prefer source files over generated, cached, vendor, build, log, backup, or temp artifacts.
    - Commit only when the user asks.
5. **Command output**
    - Filter command output only when a derived answer suffices (a count, an exit status, one line); keep the full output of builds, tests, and logs under diagnosis, and rerun unfiltered when a filter could hide the decisive line.

---

## Git Bash

1. **Scope**
    - Claude Code on Windows runs `Bash` through Git Bash; these traps apply there, and the `rust-fs-mcp` routes above avoid most of them.
2. **Exit codes**
    - A trailing probe (`ls`, `grep`, `rg`, `which`) that finds nothing fails the call: probe with `fs-info` or `fs-read` with `allowMissing: true`, or end the command with `[ -e "$f" ] && echo yes || echo no`.
3. **Paths**
    - MSYS converts paths only in arguments, not in code strings: inline `bun -e` or `python -c` code uses `C:/...` or takes the path as an argument, and `/tmp` in native code becomes `C:\tmp`.
    - Every argument of a native program that starts with `/` counts as a path, so `/models` arrives as `C:/<Git folder>/models`, and so does a flag value such as `--path-separator=/`. Put the prefixes to leave alone before the command, as in `MSYS2_ARG_CONV_EXCL='/models;--path-separator='`; `MSYS_NO_PATHCONV=1` turns off every conversion and breaks `/c/...` paths in the same command.
    - Backslash (`\`) paths: `cygpath -w` breaks word splitting; keep `\` paths double-quoted and never pass them through `xargs`, `read` without `-r`, or unquoted `pwsh -File`.
    - Process substitution `<(...)` passes `/proc/<pid>/fd/63`, which native `rg`, `git`, and `bun` cannot open; use a pipe or a temp file instead.
    - `fd` skips hidden and gitignored files; pass `-H -I` when they matter and guard captured paths with `[ -n "$f" ]`.
    - Copying a junction with `cp -r` copies the link, not the target contents, so editing the copy mutates the live file; copy from the real path or use `fs-copy`.
4. **Archives**
    - GNU `tar` cannot read `.zip` (use `unzip -q <zip> -d <dir>`) and reads `C:/x.tar` as a remote host (use `/c/...` or `--force-local`).
5. **Text and encoding**
    - `cut -c`, `head -c`, and `tail -c` split multibyte characters such as Korean into U+FFFD; read ranges with `fs-lines`, or use `awk '{print substr($0,1,N)}'` when shell text handling is unavoidable.
    - `rg -r` means `--replace`, not recursive: `rg` searches folders by itself, and `-uu` adds ignored and hidden files.
    - `$'\r'` inside `$(...)` in double quotes fails to parse; assign `cr=$'\r'` first and count CRLF lines with `rg -c $'\r$'`.
    - `sed` (with or without `-i`) and `awk` drop the CR of CRLF files, so the whole file turns into LF: edit with `fs-edit`, `fs-edit-lines`, or `fs-replace`, which keep the line endings, or run `sed -b`.
    - Absolute-path native calls can garble CP949 Korean text; prefix them with `chcp.com 65001 >/dev/null;`.
6. **Processes**
    - Windows 11 has no `wmic.exe`: use `os-processes` or `tasklist`; call PATH tools by name, never a guessed install path.
    - Native Windows interpreters treat `/dev/null` stdin as a tty and wait; pass code via heredoc or `-c`, never bare `-`.
    - `< <(tail -f /dev/null)`, `tail -f /dev/null &`, and `sleep infinity &` leave processes behind; wait for a condition with one bounded call, `timeout 55 bash -c 'until <done-or-failed>; do sleep 1; done'`.
7. **Quoted backslashes**
    - Backslash-sensitive text (`.reg`, escaped JSON) passed in single quotes can arrive altered: write it to a file with `fs-write`.

---

## Fallback

1. **Conditions**
    - Fall back only when the corrected preferred call still errors or the capability is absent.
    - State the fallback reason briefly, then return to the preferred route for later file work.
    - Use shell git only when the matching MCP git operation is unavailable.

---

## Host Limits

1. **Output size**
    - Claude Code limits MCP output to 25,000 tokens by default; `MAX_MCP_OUTPUT_TOKENS` changes that limit for tools that do not declare their own.
    - Without a declared limit, Claude Code saves a successful text result longer than 50,000 characters to a file and leaves only the file path in the conversation.
    - The server declares `_meta` `anthropic/maxResultSizeChars` on every tool from its output budget, capped at the 500,000-character ceiling Claude Code accepts, so results stay inline.
    - Image results stay subject to `MAX_MCP_OUTPUT_TOKENS`.
2. **Tool search**
    - Claude Code defers MCP tool definitions by default and loads them on demand through `ToolSearch`.
    - The server marks `fs-read`, `fs-lines`, `fs-search`, `fs-find`, `fs-edit`, `fs-edit-lines`, `fs-write`, `fs-tree`, `fs-info`, `fs-delete`, `fs-diff`, `git-status`, `git-diff`, `git-show`, `web-search`, `web-fetch`, `web-extract`, `web-download`, and `os-processes` (Windows only) with `_meta` `anthropic/alwaysLoad: true`, so those 19 tools (18 off Windows) load upfront; `defer` under `[tools]` in the server's config.toml takes names out of that set, and a deferred tool stays callable.
3. **Permissions**
    - An allow rule `mcp__rust-fs-mcp__*` (or `mcp__rust-fs-mcp`) in `permissions.allow` approves every tool from this server.
    - One tool takes its full name, such as `mcp__rust-fs-mcp__fs-read`.
4. **Result shape**
    - The server matches the `initialize` client name `claude-code` (recorded from Claude Code 2.1.318) and keeps the default envelope: `content` carries a header line and the body sits in `structuredContent`.
    - Claude Code passes the serialized `structuredContent` to the model, so the body arrives intact.
    - `compress = "lossless"` in the server's config.toml switches every result to one plain `content` text block.
    - With a plain `content` text block, an `fs-read` image still arrives as an image block after the text block.

---

## Known Cost

1. **Git**
    - Multi-revision `git-show` is efficient with `objects[]` and `stat: true`.
    - Use `git-diff` with `nameOnly` for changed-file lists.
    - Each git command is stopped after 120 seconds, commit hooks included; run a commit whose hooks take longer through the shell.
2. **Web**
    - `web-fetch` opens a client-rendered (SPA) page only when the server's config.toml has `browser = true` under `[web]` (default false), a Chromium-based browser is installed, and no `[web] proxy` is set; no tool clicks, types, logs in, or passes a CAPTCHA.
    - A `[note: ...]` line in a `web-fetch` result marks a nearly empty page that could not be completed; follow the next step it names instead of treating the text as the page.
    - Web tools use the `wreq` transport by default: it imitates Chrome 149 (`profile` under `[web]` picks 149 or 148), keeps cookies in memory, and spends one `timeoutMs` budget on all redirects and retries. `transport = "ureq"` under `[web]`, or a `--no-default-features` build, uses a plain client instead.
    - A `userAgent` of Chrome 148 or 149, or of Safari 26 on a Mac, gets the headers and TLS behavior of that browser; any other one is sent without the `Sec-Ch-Ua*` client hints.
    - A bare HTTP 403 without a bot challenge is asked once more as the other Chrome version (`identity_retry` under `[web]`); a custom `userAgent` and `web-download` skip that retry.
    - `maxBytes` counts decompressed bytes. With `[web] proxy`, requests go through the proxy except to `localhost`, `127.0.0.1`, and `::1`, and addresses that are not public stay refused.
    - `web-search` reads every engine through an unofficial route that can change; the result names the engine that answered and why earlier ones did not, and `auto` skips an engine that refused for 5 minutes.
    - A host that drops connections fails within seconds with `connect timed out (host unreachable from this network)`, and at once for 5 minutes after a second check in the background also timed out: use another source. Only a `timeoutMs` above the tool's default dials such a host again.
    - `web-fetch` names a bot challenge or a redirect to a login page in its error; with `fallback` (default true) it retries these, HTTP 403, 429, or 503, or a redirect loop with a second client identity, then with `[web] browser = true` in an installed Chromium-based browser (headless, empty profile), then through a Wayback Machine snapshot that can be outdated, and the result names the source.
    - Reddit and other sites that answer with a JavaScript check need `browser = true` under `[web]` in the server's config.toml; when an error says that the browser is off, tell the user about that setting.
    - Refusals are remembered for 5 minutes. The page's own address is still asked first, but when it refuses again, the Wayback Machine goes before the other steps, and when it had no copy either, the call fails without them. After two refused pages without a readable answer, the Wayback Machine goes first for the whole host. A `timeoutMs` raised to the value the error names tries every step again.
    - `web-download`, `fetchTop`, and `fs-read` with `isUrl` report a redirect to a login page as an error and run no fallback.
    - Set `fallback: false` when no other service may see the URL; a refused URL with credentials or a token-like query key is not sent to the Wayback Machine, but a secret inside the URL path is not recognized.
3. **Structural rewrite**
    - `fs-replace` `mode: "ast"` needs the `ast-grep` CLI; without it the mode returns an install-guidance error, and every other tool keeps working.
    - The server looks for `ast-grep` in `RUST_FS_MCP_AST_GREP` (absolute, or relative to the server working directory), then on Windows in the server executable folder, `System32`, and the Windows folder, then in absolute `PATH` entries, and last in the native executable of an npm `@ast-grep/cli` install beside its `ast-grep.cmd` shim.
    - A `.cmd`, `.bat`, or `.ps1` wrapper set in `RUST_FS_MCP_AST_GREP` resolves to the npm native executable or errors, and `sg` is never used as a fallback.
    - `ast-grep` parses UTF-8 only, so `mode: "ast"` accepts only UTF-8 files without BOM; `lang` applies whatever the extension is, and a file that does not parse as `lang` is refused.
    - Rust macro arguments such as `assert!` and `format!` are token trees, so `mode: "ast"` patterns do not match inside them.
    - A `mode: "ast"` timeout or an `ast-grep` output over the pipe cap refuses the whole rewrite, so nothing is applied.
4. **fancy-regex**
    - `fs-search` and `fs-replace` regex mode switch to fancy-regex for look-around and backreferences, and each such item runs in a kill-able worker process; with the warm standby worker that adds about 3 ms (measured 2026-11-11: 8.6 ms against 5.6 ms without look-around), and other calls never spawn it.
    - The worker stops at `timeout_ms` (`fs-replace`, default 25000) or `timeout_ms` + 1 s (`fs-search`); a kill or worker crash fails that item, nothing is written, and the server keeps running.
    - An invalid `fs-search` regex, including a fancy-regex syntax error, falls back to a literal search; `fs-replace` errors instead.
5. **fs-find dates**
    - `changedWithin` and `changedBefore` dates without an offset are local time like `fd`; `TZ` is honored, and an IANA name in `TZ` needs ICU on Windows 10 1703+.
    - `details` still prints modification times in UTC RFC 3339.
6. **Image and PDF conversion**
    - `fs-read` converts non-web images through `magick`, and `fs-read`, `web-fetch`, and `fetchTop` read PDF text through `pdftotext`; the server finds each in `RUST_FS_MCP_MAGICK` or `RUST_FS_MCP_PDFTOTEXT` (an absolute path), then in absolute `PATH` entries.
    - Without `magick`, a png, jpg, gif, or webp goes out unchanged and a non-web format returns an error; without `pdftotext`, a PDF read returns an error; every other tool keeps working, and each program runs without a shell, with the file path as one argv item.
7. **Database**
    - `db-sqlite` opens its own connection per call, so `BEGIN` and `COMMIT` sit in one call; `maxRows` defaults to 1000 (cap 10000) and `timeout_ms` to 30000 (cap 600000), and there is no statement gate.
    - `readOnly: true` opens the file read-only, so SQLite refuses every write to it; `VACUUM` (including `VACUUM INTO`, which would write a new file) is refused, while TEMP tables and query-form `PRAGMA`s still work.
    - `db-redis` runs calls one at a time under one global lock.
    - A Redis reply past 64 MiB stops the batch, closes the connection, and leaves later commands unsent.

---

## Host Docs

1. **Claude Code**
    - MCP setup, scopes, output limits, and tool search: <https://code.claude.com/docs/en/mcp>
    - `CLAUDE.md` and imports: <https://code.claude.com/docs/en/memory>
    - Built-in tool names: <https://code.claude.com/docs/en/tools-reference>
    - Permission rules for MCP tools: <https://code.claude.com/docs/en/permissions>
