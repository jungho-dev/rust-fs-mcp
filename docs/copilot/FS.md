# rust-fs-mcp Routing Guide for GitHub Copilot

## Purpose

1. **Scope**
    - The routing guide GitHub Copilot in VS Code loads so the agent prefers `rust-fs-mcp` tools over its built-in tools for file, search, git, and web work.
    - It covers only the routes the server provides; build, test, and runtime work stays on the terminal.
    - VS Code runs agent sessions in the Copilot harness or the Local harness, which VS Code has deprecated; the built-in tool names below are the Local harness reference names, and the Copilot harness lists its own tools in the **Tools** tab.
    - It also covers GitHub Copilot CLI (`copilot`): sections and items labeled CLI apply to the CLI only, and the rest describes VS Code.
2. **Tool names**
    - Server tool names are hyphenated (`read-whole-files`), and this guide uses those short names.
    - A custom agent's `tools` list takes `<server name>/*` to include every tool a server publishes, so `rust-fs-mcp/*` covers this server.
    - Type `#` in the chat input to see the tool references the session offers.
3. **CLI tool names**
    - Copilot CLI sends an MCP tool to the model as `<server>-<tool>` and replaces characters other than `a-z`, `A-Z`, `0-9`, `-`, and `_` with `-`, so a server registered as `rust-fs-mcp` exposes `rust-fs-mcp-read-whole-files`.
    - The CLI caps the combined name at 64 characters; every `rust-fs-mcp-<tool>` name stays under that.
4. **Supported hosts**
    - `rust-fs-mcp` supports only five MCP hosts: Claude Code, OpenAI Codex, GitHub Copilot (VS Code agent mode and Copilot CLI), Gemini CLI, and OpenCode.
    - Each host has its own guide under `docs/<agent>/FS.md`; other MCP clients may connect but are not supported.

---

## Setup

### 1. Register With The Portable Format

1. **Copilot format**
    - Workspace-root `.mcp.json`, or `~/.copilot/mcp-config.json` (`$COPILOT_HOME/mcp-config.json` when `COPILOT_HOME` is set) for the user, defines servers under a top-level `mcpServers` object.
    - Copilot harness sessions read this format directly. VS Code expects `type`, and Copilot CLI also expects `args` and `tools`.
    - Do not copy an entry between the two formats without checking the top-level key.
    - Copilot CLI also reads `~/.copilot/mcp-config.json` and documents more required fields for a local entry; use the CLI entry in section 5 for that file.

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "type": "stdio",
      "command": "/absolute/path/to/rust-fs-mcp",
      "args": [],
      "tools": ["*"]
    }
  }
}
```

### 2. Register With .vscode/mcp.json

1. **Local harness format**
    - Only for existing Local harness setups; a new setup uses the portable format above.
    - `.vscode/mcp.json` in the workspace, or `mcp.json` in the user profile (**MCP: Open User Configuration**), defines servers under a top-level `servers` object.
    - Each stdio entry needs `type: "stdio"` and `command`; the server takes no arguments, so `command` is the absolute binary path.
    - Copilot harness sessions do not read this file directly; VS Code forwards eligible servers from it to the session.
    - On Windows, point `command` to `rust-fs-mcp.exe` and use forward slashes or escaped backslashes.
    - Config invariant: `rust-fs-mcp` MUST run its `.exe` directly from config `command` with empty `args` and NO proxy.

```json
{
  "servers": {
    "rust-fs-mcp": {
      "type": "stdio",
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 3. Load This Guide

1. **Instruction file**
    - Copilot reads the project file `.github/copilot-instructions.md` or `AGENTS.md`, plus file-scoped `.github/instructions/**/*.instructions.md` files.
    - User-level instructions live in `~/.copilot/copilot-instructions.md` and `~/.copilot/instructions/**/*.instructions.md`.
    - Paste the sections of this file into `.github/copilot-instructions.md`, or save them as `.github/instructions/rust-fs-mcp.instructions.md` with an `applyTo: '**'` header.
    - A Markdown link to this file does not guarantee its contents reach the model, so copy the sections instead of linking.
    - In Local sessions, `github.copilot.chat.codeGeneration.useInstructionFiles` includes `.github/copilot-instructions.md` and `chat.includeApplyingInstructions` includes matching `.instructions.md` files.

```markdown
---
applyTo: '**'
---
# rust-fs-mcp Routing Guide for GitHub Copilot
```

### 4. Register With Copilot CLI

1. **CLI command**
    - `copilot mcp add <name> -- <command>` adds a local stdio server to the user configuration `~/.copilot/mcp-config.json`; the server takes no arguments, so the command is the absolute binary path.
    - `--tools` filters the server's tools (`*` by default), and `--timeout` sets the discovery and tool-call timeout in milliseconds (default `30000`).
    - `/mcp add` in an interactive session fills the same configuration through a form, and the server is available without a restart.
    - `copilot mcp list` and `copilot mcp get rust-fs-mcp` show the server, its status, and its tools.

```bash
copilot mcp add rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

### 5. Register With mcp-config.json

1. **CLI config file**
    - Copilot CLI reads user servers from the top-level `mcpServers` object in `~/.copilot/mcp-config.json`; `COPILOT_HOME` replaces the whole `~/.copilot` directory, so the file moves to `$COPILOT_HOME/mcp-config.json`.
    - A local entry takes `type` (`"local"` or `"stdio"`), `command`, `args`, and `tools`; the CLI reference marks `command`, `args`, and `tools` as required, so pass an empty `args` array and `["*"]` for every tool.
    - Workspace `.mcp.json` files from the working directory up to the Git root, and `.github/mcp.json`, load once the folder is trusted and take precedence over the user file for the same server name.
    - The CLI does not read `.vscode/mcp.json`, because it does not support that file's `servers` key.
    - `--additional-mcp-config` adds a server for one session only.
    - On Windows, point `command` to `rust-fs-mcp.exe` and use forward slashes or escaped backslashes.
    - Config invariant: `rust-fs-mcp` MUST run its `.exe` directly from config `command` with empty `args` and NO proxy.

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "type": "local",
      "command": "/absolute/path/to/rust-fs-mcp",
      "args": [],
      "tools": ["*"]
    }
  }
}
```

### 6. Load This Guide In Copilot CLI

1. **CLI instruction files**
    - Copilot CLI merges `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `.github/copilot-instructions.md`, `.github/instructions/**/*.instructions.md`, and `.claude/rules/**/*.md` from the Git root and the working directory.
    - It also reads `$HOME/.copilot/copilot-instructions.md`, `$HOME/.copilot/instructions/**/*.instructions.md`, and the directories listed in `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`.
    - `AGENTS.md`, `CLAUDE.md`, and `.github/copilot-instructions.md` accept `@path` import lines, relative to the instruction file or absolute, so copy this file next to one of them and import it with `@FS.md`.
    - `copilot instruction list` prints the instruction sources the CLI discovered, and `--no-custom-instructions` turns them off.

```markdown
# AGENTS.md

@FS.md
```

---

## Native Tools

1. **Replaced by rust-fs-mcp**
    - `#read/readFile`: `read-whole-files` for whole files and batches, `read-file-lines` for line ranges.
    - `#search/textSearch`: `search-file-contents`.
    - `#search/listDirectory`: `show-folder-tree`.
    - `#search/fileSearch`: `find-paths-by-attributes`.
    - `#search/changes`: `show-git-status` and `show-git-diff`.
    - `#edit/createDirectory`: `create-folder`.
    - `#execute/runInTerminal` running `cat`, `ls`, `grep`, or `git` for file and git work: the matching read, list, search, or git tool.
    - `#execute/runInTerminal` running `fd`, `sd`, or `diff` for file work: `find-paths-by-attributes`, `replace-pattern-in-files`, or `compare-two-files`.
    - `#execute/runInTerminal` running `wc -l`, `file`, `sha256sum`, or `tasklist`: `get-path-info` or `list-processes`.
    - `#execute/runInTerminal` running `sqlite3`: `run-sqlite-sql`.
    - `#web/fetch` for a raw or batched URL body: `fetch-page-text`.
    - Search-engine queries: `search-web`.
2. **Native stays preferred**
    - `#edit/editFiles` for targeted manual edits and `#edit/createFile` for deliberate file creation.
    - `#edit/editNotebook` for notebooks.
    - `#search/codebase` and `#search/usages` for semantic code search and symbol references, with `search-file-contents` for text checks.
    - `#execute/runInTerminal` for build, test, runtime, package, network, or CLI behavior outside these routes.
3. **Native as fallback**
    - `#read/readFile`, `#search/textSearch`, and `#search/listDirectory` only when the matching `rust-fs-mcp` call errors or lacks the capability.
    - `#search/fileSearch` for glob-pattern file discovery only when `find-paths-by-attributes` errors.
    - A host search tool only when `search-web` errors on every engine.
4. **CLI replaced by rust-fs-mcp**
    - `view` on a file: `read-whole-files` for whole files and batches, `read-file-lines` for line ranges.
    - `view` on a directory: `show-folder-tree`.
    - `grep` (or `rg`): `search-file-contents`.
    - `glob`: `find-paths-by-attributes`.
    - `bash` or `powershell` running `cat`, `ls`, `grep`, or `git` for file and git work: the matching read, list, search, or git tool.
    - `bash` or `powershell` running `fd`, `sd`, or `diff` for file work: `find-paths-by-attributes`, `replace-pattern-in-files`, or `compare-two-files`.
    - `bash` or `powershell` running `wc -l`, `file`, `sha256sum`, or `tasklist`: `get-path-info` or `list-processes`.
    - `bash` or `powershell` running `sqlite3`: `run-sqlite-sql`.
    - `web_fetch` for a raw or batched URL body: `fetch-page-text`.
    - Search-engine queries: `search-web`.
5. **CLI native stays preferred**
    - `edit` for targeted manual edits and `create` for deliberate file creation.
    - `apply_patch` on the models that use it instead of `edit` and `create`.
    - `bash` or `powershell` for build, test, runtime, package, network, or CLI behavior outside these routes.
6. **CLI native as fallback**
    - `view` and `grep` only when the matching `rust-fs-mcp` call errors or lacks the capability.
    - `glob` for pattern-based file discovery only when `find-paths-by-attributes` errors.
    - A host search tool only when `search-web` errors on every engine.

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
    - Targeted manual edit: `#edit/editFiles`, or `edit` in Copilot CLI.
    - Deliberate file creation in Copilot CLI: `create`.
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
    - Structural questions (symbols, callers, references) go to `#search/usages` or a code graph first, and `search-file-contents` serves text checks.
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
    - Probe existence with `get-path-info` or `allowMissing: true`, not a trailing terminal `ls` or `rg` probe: a no-match probe exits non-zero and reads as a failed command.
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
    - Use terminal git only when the matching MCP git operation is unavailable.

---

## Host Limits

1. **Tool count**
    - A Local harness request can have at most 128 tools enabled; this server adds 27 tools (26 off Windows), and `query-mysql-readonly` and `run-redis-command` add one each when config.toml enables them.
    - Deselect tools or whole MCP servers with **Configure Tools** when a request passes that limit.
2. **Approval**
    - `chat.tools.eligibleForAutoApproval` set to `false` for a tool always requires manual approval for it.
    - `chat.tools.global.autoApprove` auto-approves tools across all workspaces.
    - Enabling a tool makes it available but does not bypass approval.
3. **CLI output size**
    - Copilot CLI saves tool output larger than 20 KiB to a temporary file by default, MCP tools included, and gives the model the file path and a preview.
    - `COPILOT_LARGE_OUTPUT_THRESHOLD_BYTES` changes that limit in UTF-8 bytes; otherwise keep `rust-fs-mcp` batches and ranges small enough to stay under it.
4. **CLI approval**
    - `--allow-tool='rust-fs-mcp'` allows every tool from this server without prompting, and `--allow-tool='rust-fs-mcp(read-whole-files)'` allows one tool.
    - `--deny-tool` takes the same patterns, and deny rules win over allow rules, even with `--allow-all` or a saved approval.
    - `--allow-tool` and `--deny-tool` apply to the current session only; an approval chosen at a prompt for the current location is saved to `permissions-config.json` in the configuration directory.
    - `--available-tools` and `--excluded-tools` limit which tools the model sees at all.
5. **CLI tool loading**
    - When tool search is active, the CLI can defer MCP tools behind search; `"deferTools": "never"` on the server entry keeps its tools visible.
    - By default the CLI puts only allowlisted servers' initialization instructions in the system prompt and retrieves other servers' instructions on demand; `--allow-all-mcp-server-instructions` includes all of them up front.
6. **Result shape**
    - The server matches the VS Code client names `Code - OSS`, `Visual Studio Code`, and `Visual Studio Code - Insiders` and returns one plain `content` text block with no `structuredContent`, because VS Code otherwise shows the serialized `structuredContent` JSON in place of the text.
    - VS Code was not launched for this guide: `Code - OSS` comes from the VS Code source, and the two official names are the documented product names.
    - The server sends no `instructions`; usage lives in `docs/copilot/FS.md`.
    - A `read-whole-files` image arrives as an image block after the text block.
7. **CLI result shape**
    - The server matches the client name `copilot-cli` (recorded from Copilot CLI 1.0.107) and returns one plain `content` text block with no `structuredContent`.
    - CLI results are capped at 19,000 bytes, below the 20 KiB point where the CLI saves output to a file; continue a truncated item from its `next:` marker.
    - The server sends no `instructions`; usage lives in `docs/copilot/FS.md`.
    - A `read-whole-files` image arrives as an image block after the text block.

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

1. **GitHub Copilot in VS Code**
    - Add MCP servers: <https://code.visualstudio.com/docs/agent-customization/mcp-servers>
    - MCP configuration formats: <https://code.visualstudio.com/docs/agents/reference/mcp-configuration>
    - Custom instructions: <https://code.visualstudio.com/docs/agents/reference/custom-instructions-reference>
    - Built-in tool references: <https://code.visualstudio.com/docs/agents/reference/tools-reference>
    - Tool approvals: <https://code.visualstudio.com/docs/agents/run/approvals>
2. **GitHub Copilot CLI**
    - Add MCP servers and `mcp-config.json`: <https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers>
    - Command options, tool names, permission patterns, MCP naming, and instruction files: <https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference>
    - Allowing and denying tools: <https://docs.github.com/en/copilot/how-tos/copilot-cli/use-copilot-cli/allowing-tools>
    - Configuration directory and `COPILOT_HOME`: <https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference>
    - Large tool output: <https://docs.github.com/en/copilot/concepts/prompting-and-context/context-management>
