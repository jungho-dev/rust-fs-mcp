# Architecture

## Source Tree

```markdown
rust-fs-mcp/
├── src/
│   ├── main.rs : binary entry, starts the stdio server or an --isolated-worker process
│   ├── lib.rs : public facade for the core, protocol, and tools modules
│   ├── protocol/
│   │   ├── mod.rs : protocol module gateway, protocol::server re-export
│   │   ├── jsonrpc/
│   │   │   ├── mod.rs : JSON-RPC transport gateway
│   │   │   ├── server.rs : JSON-RPC line loop, version negotiation, ping, concurrent tools/call dispatch with a bounded waiting queue, an error reply for a panicking tool, notifications/cancelled, exit after stdin closes
│   │   │   ├── panic_tests.rs : a panicking tool gets an error reply, the server keeps running, the release profile unwinds
│   │   │   └── stdio_tests.rs : exit after stdin closes, array calls, and memory of large lines
│   │   └── catalog/
│   │       ├── mod.rs : tool catalog gateway
│   │       └── tools.rs : tool names, titles, one description per tool, input schemas with notes on the parameters whose names mislead, published schemas without rarely sent keys, annotations, always-load set minus [tools] defer, list-processes on Windows only, run-sqlite-sql always listed, query-mysql-readonly and run-redis-command listed only when configured
│   ├── tools/
│   │   ├── mod.rs : tool-name dispatcher, legacy module aliases
│   │   ├── args/
│   │   │   ├── mod.rs : argument domain gateway
│   │   │   ├── arg_shape.rs : argument-shape repair and schema check of every call before dispatch
│   │   │   ├── arg_check.rs : field checks against the input schema, closest-key hints, value conversion
│   │   │   ├── dispatch_tests.rs : wrong keys, types, and shapes for every catalog tool
│   │   │   └── common.rs : argument readers and path rules shared by all domains
│   │   ├── fs/
│   │   │   ├── mod.rs : fs domain gateway, cross-handler tests
│   │   │   ├── read.rs : read-whole-files, encodings, images (converted and downscaled through convert.rs), PDF text, isUrl reads
│   │   │   ├── lines.rs : read-file-lines
│   │   │   ├── write.rs : write-file, atomic commit that keeps links, permissions, attributes, and CRLF line endings, changed-on-disk check
│   │   │   ├── dir.rs : create-folder, show-folder-tree, links shown but not entered, exclude patterns
│   │   │   ├── path_ops.rs : copy-path, move-path with staged moves across volumes that keep read-only items, delete-path-permanently, get-path-info
│   │   │   ├── edit.rs : replace-text-block, edit-lines-by-number, dryRun previews
│   │   │   ├── edit_hint.rs : nearest-text hint and ready retry when old_string is not found
│   │   │   ├── replace.rs : replace-pattern-in-files, sd-style regex, literal, and ast rewrites, all-or-nothing writes, edit spans for large-file diffs
│   │   │   ├── compare.rs : compare-two-files, git-free unified diff
│   │   │   ├── convert.rs : PDF text through pdftotext and non-web images to WebP through magick, no shell
│   │   │   └── shared.rs : item readers, touched-path extractors, write locks per real file across servers
│   │   ├── search/
│   │   │   ├── mod.rs : search-file-contents handler, engine choice, output modes, totalCount in the unit of the mode, notes on what was not searched
│   │   │   ├── matcher.rs : regex and fancy-regex matchers, smart-case
│   │   │   ├── walk.rs : parallel walk in path order, grep sink for lines, file names, counts, or matched parts, budgets, count past the cut, record of skipped items
│   │   │   ├── find.rs : find-paths-by-attributes, fd-style name, type, size, and time filters, glob reading of patterns, second look at the skipped entries when nothing matched
│   │   │   ├── passed.rs : find-paths-by-attributes walk filter, record of the hidden and default-excluded entries it passed over
│   │   │   ├── ast.rs : ast-grep CLI rewrite edits for replace-pattern-in-files mode "ast", lang for any extension
│   │   │   └── tests.rs : search-file-contents end-to-end tests
│   │   ├── git/
│   │   │   ├── mod.rs : git domain gateway
│   │   │   ├── repo.rs : git CLI runner, ancestor-walk toplevel resolution with rev-parse fallback, detached work trees read-only
│   │   │   ├── scope.rs : names read from the requested folder, pathspecs, turns of calls that change one work tree
│   │   │   ├── snapshot.rs : index listing and HEAD commit read from the git folder without a git run, git asked for every other shape
│   │   │   ├── worktree.rs : show-git-status, stage-git-changes
│   │   │   ├── commit.rs : commit-git-staged, amend-git-commit, message checks, messagePath without its BOM
│   │   │   ├── content.rs : git output that carries file contents, UTF-8 or EUC-KR/CP949 decoding per file
│   │   │   └── inspect.rs : show-git-diff, show-git-revision
│   │   ├── web/
│   │   │   ├── mod.rs : web domain gateway, shared field readers
│   │   │   ├── search.rs : search-web, engine choice, page reads for fetchTop
│   │   │   ├── fetch.rs : fetch-page-text, fallback and page completion, notes on nearly empty pages, cached text for offset
│   │   │   ├── pdf.rs : text of a fetched PDF through pdftotext, from a temporary file deleted afterwards, shared with search-web and read-whole-files, removal of files a killed server left
│   │   │   ├── extract.rs : convert-html-to-text
│   │   │   └── download.rs : download-url-to-file, removal of temporary files a killed server left
│   │   ├── sys/
│   │   │   ├── mod.rs : system tool domain gateway
│   │   │   └── proc.rs : list-processes, in-process process table through wtsapi32, name and PID filters, first line with the listed and matching counts, Windows only
│   │   ├── sql/
│   │   │   ├── mod.rs : sql domain gateway
│   │   │   ├── query.rs : query-mysql-readonly handler, row and time limits capped by the config
│   │   │   ├── gate.rs : read-only statement gate, blocked functions that wait, lock, or change server state
│   │   │   ├── session.rs : one cached connection, READ ONLY transaction, one deadline per call, KILL QUERY on timeout or cancel
│   │   │   └── render.rs : result rows as JSON objects
│   │   ├── sqlite/
│   │   │   ├── mod.rs : sqlite domain gateway
│   │   │   ├── query.rs : run-sqlite-sql handler on bundled SQLite (rusqlite, compiled from C), connection per call, interrupt watchdog for time limit and cancel, optional transaction wrap, row and time limits
│   │   │   ├── guard.rs : lock waits that end at the deadline or on cancel, refusal of read-only VACUUM and process-wide PRAGMA values
│   │   │   ├── params.rs : params and namedParams binding
│   │   │   └── render.rs : result rows as JSON objects, BLOB as hex
│   │   └── redis/
│   │       ├── mod.rs : redis domain gateway
│   │       ├── command.rs : run-redis-command handler, config.toml targets only, limits capped by the target values
│   │       ├── gate.rs : command gate for server escape and admin changes, streaming, connection state, Lua scripting, blocking waits, MULTI pairing
│   │       ├── session.rs : serialized runs, one idle connection per target, PING before reuse, idle reaper
│   │       └── render.rs : replies as one JSON line per command
│   └── core/
│       ├── mod.rs : core module gateway, flat core::<name> re-exports
│       ├── call/
│       │   ├── mod.rs : tool-call plumbing gateway
│       │   ├── args_ref.rs : args_path argument indirection
│       │   ├── batch.rs : batch runners, worker pool, batch result format
│       │   ├── budget.rs : one deadline and cancel flag for database waits
│       │   ├── budget/
│       │   │   ├── loopback.rs : test-only accept for fake servers, ends by itself when a client never connects or goes silent
│       │   │   └── stopwatch.rs : test-only clock for end-on-time checks, widens a limit by the delay of a busy machine
│       │   ├── cancel.rs : tools/call cancel registry, per-thread cancel scope
│       │   └── response.rs : RawResult, response envelope, per-host output budget
│       ├── config/
│       │   ├── mod.rs : config gateway
│       │   ├── paths.rs : home expansion, path normalization
│       │   ├── nearby.rs : nearest folder and closest names for a path that does not exist, shared by all file, search, and git tools
│       │   ├── settings.rs : config.toml loader ([output], [web], [tools], [mysql], [redis])
│       │   ├── redis.rs : [redis] and [redis.<name>] targets, key defaults, name rules
│       │   └── client.rs : MCP host detection, per-host result policy
│       ├── process/
│       │   ├── mod.rs : child-process gateway
│       │   ├── external.rs : git, ast-grep, pdftotext, and magick runs with timeouts and cancel, binary resolution, raw-byte output
│       │   ├── tree.rs : one external tool with everything it starts, Job Object on Windows and process group elsewhere, git stops without lock files
│       │   └── isolate.rs : kill-able worker process for fancy-regex jobs, one idle standby worker, guard process that ends a tool when the server is killed
│       ├── redis/
│       │   ├── mod.rs : RESP2 client gateway
│       │   ├── connection.rs : plain TCP connection, AUTH, SELECT, one command per round trip, redirects returned
│       │   ├── resp.rs : RESP2 framing, argv encoding, bounded reply parser
│       │   └── fake_server.rs : test-only loopback Redis server
│       ├── sql/
│       │   ├── mod.rs : MySQL wire client gateway
│       │   ├── password.rs : password from an environment variable, a DPAPI-sealed file, or the config value
│       │   ├── types.rs : connect options, row limits, result sets, statement summaries
│       │   ├── error.rs : client error type, timeout marker
│       │   ├── connection.rs : plain TCP connection, I/O timeout, close
│       │   ├── handshake.rs : handshake, mysql_native_password and caching_sha2_password authentication
│       │   ├── statement.rs : COM_QUERY execution, result-set reading under row limits
│       │   ├── packet.rs : packet framing, payload readers
│       │   ├── digest.rs : SHA-1 and SHA-256 for the authentication scrambles
│       │   ├── rsa.rs : RSA-OAEP encryption with the server public key
│       │   ├── random.rs : OS random source for the RSA-OAEP seed
│       │   └── fake_server.rs : test-only loopback MySQL server
│       ├── text/
│       │   ├── mod.rs : text layer gateway
│       │   ├── diff.rs : shared unified-diff engine (similar), CRLF folding, edit-span diff for large replace previews
│       │   └── encoding.rs : UTF-16 and EUC-KR/CP949 decode and re-encode, test that tells text with NUL bytes from binary
│       └── web/
│           ├── mod.rs : web layer gateway
│           ├── browser.rs : short headless run of an installed Chromium-based browser with an empty profile
│           ├── challenge.rs : detection of bot challenges, CAPTCHA pages, JavaScript checks, and login pages a redirect leads to
│           ├── devtools.rs : small Chrome DevTools Protocol client over one loopback WebSocket
│           ├── dial.rs : TCP connect step before every direct request, address race with a short limit, five-minute memory of hosts that dropped connections twice
│           ├── fallback.rs : steps for refused or script-only pages, second client identity, installed browser when [web] browser is on, Wayback Machine snapshot
│           ├── gate.rs : loopback filter proxy that applies the SSRF check to a started browser
│           ├── host_memory.rs : five-minute memory of the step that worked per host and the refusals per page
│           ├── http.rs : HTTP client, SSRF guard, RFC 3986 URL resolution
│           ├── profile.rs : Chrome 148/149 profiles (emulation, Windows header set, custom User-Agent matching, CR/LF/NUL rejection)
│           ├── wreq_transport.rs : default wreq transport (browser emulation, coherent headers, cookie jar, decompression, streaming body cap, proxy, identity retry, sanitized errors)
│           ├── search/
│           │   ├── mod.rs : engine order, time split, pauses for refusing or unreachable engines
│           │   ├── google.rs : Google Programmable Search element client
│           │   ├── duckduckgo.rs : DuckDuckGo HTML page through a form POST
│           │   ├── yandex.rs : Yandex site-search page in whole-web mode, main search page second
│           │   └── seznam.rs : Seznam result page
│           ├── html.rs : text, markdown, links, and readability converters
│           ├── dom.rs : HTML tree builder, streamed template parts moved to their place
│           └── entities.rs : HTML character references
├── tests/
│   ├── tool_matrix.rs : calls every always-listed catalog tool through dispatch
│   ├── isolation.rs : runaway fancy-regex kill and worker crash checks against the real binary
│   ├── process_cleanup.rs : no process or git lock file left after a cancelled call, a closed stdin, or a killed server
│   ├── web_runtime.rs : web tools of the real binary against loopback servers, profile headers, SSRF rejection, unreadable and login pages, failed downloads
│   ├── sqlite_query.rs : run-sqlite-sql against real database files, transactions, lock waits, cancel, read-only and row limits
│   ├── performance.rs : ignored local timing workload
│   ├── support/disk_watch.rs : disk counterpart of stopwatch.rs, measures how long the disk held a file step up
│   └── fixtures/web-search/ : saved Yandex and Seznam result pages for the parser tests
├── bench/
│   └── results/ : benchmark result snapshots
├── docs/
│   ├── claude/FS.md : Claude Code routing guide
│   ├── codex/FS.md : Codex routing guide
│   ├── copilot/FS.md : GitHub Copilot routing guide
│   ├── gemini/FS.md : Gemini CLI routing guide
│   ├── opencode/FS.md : OpenCode routing guide
│   ├── reference.md : tools, parameters, responses, configuration, network use, limitations (Korean: reference-ko.md)
│   ├── development.md : build, checks, tests (Korean: development-ko.md)
│   └── config.example.toml : annotated config.toml template with every key
├── .github/workflows/
│   ├── ci.yml : fmt, clippy, build, test per target, no-default-features check, MSRV 1.98 check
│   └── release.yml : per-target release archives and checksums
├── .cargo/config.toml : vendor source replacement, local linker, build environment (libclang, CMake/Ninja, C++ runtime), test environment isolation
├── .cmd/
│   ├── build.cmd : Windows release deploy, build and Authenticode signing in staging, then swap of the live binary
│   ├── publish.cmd : crates.io publish
│   ├── fp-report.cmd : launcher for fp-report.ps1
│   ├── fp-report.ps1 : antivirus false-positive evidence bundle for the release exe
│   └── sign.ps1 : release exe signing (company or local cert)
├── assets/icon/ : app icon (rust-fs-mcp.webp and -small.webp masters, build_icon.py, generated rust-fs-mcp.ico)
├── build.rs : Windows icon, VERSIONINFO and manifest, static C++ runtime for gnullvm so the exe needs no extra DLL
├── Cargo.toml : package metadata, dependencies, features (default web-wreq: wreq with stream, wreq-util, tokio, futures-util), release profile that unwinds on a panic
├── README.md : short start page (Korean: README-ko.md)
├── CHANGELOG.md : recent versions and changes since 0.4.x (Korean: CHANGELOG-ko.md)
├── ARCHITECTURE.md : source tree (Korean: ARCHITECTURE-ko.md)
└── LICENSE.md : Apache-2.0
```
