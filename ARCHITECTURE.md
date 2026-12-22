# Architecture

## Source Tree

```markdown
rust-fs-mcp/
├── src/
│   ├── main.rs : binary entry, starts the stdio server or the --isolated-worker job runner
│   ├── lib.rs : public facade for the core, protocol, and tools modules
│   ├── protocol/
│   │   ├── mod.rs : protocol module gateway, protocol::server re-export
│   │   ├── jsonrpc/
│   │   │   ├── mod.rs : JSON-RPC transport gateway
│   │   │   └── server.rs : JSON-RPC line loop, version negotiation, ping, concurrent tools/call dispatch, notifications/cancelled
│   │   └── catalog/
│   │       ├── mod.rs : tool catalog gateway
│   │       └── tools.rs : tool names, titles, input schemas, annotations, always-load set, proc-list on Windows only, sqlite-query always listed, mysql-query and redis-command listed only when configured
│   ├── tools/
│   │   ├── mod.rs : tool-name dispatcher, legacy module aliases
│   │   ├── args/
│   │   │   ├── mod.rs : argument domain gateway
│   │   │   ├── arg_shape.rs : argument-shape absorption before dispatch
│   │   │   └── common.rs : argument readers and path rules shared by all domains
│   │   ├── fs/
│   │   │   ├── mod.rs : fs domain gateway, cross-handler tests
│   │   │   ├── read.rs : file-read, encodings, images (converted and downscaled through convert.rs), PDF text, isUrl reads
│   │   │   ├── lines.rs : file-read-line-range
│   │   │   ├── write.rs : file-write, atomic temp-file writer
│   │   │   ├── dir.rs : dir-create, dir-list, exclude patterns
│   │   │   ├── path_ops.rs : path-copy, path-move, path-remove, path-stat
│   │   │   ├── edit.rs : file-edit, file-edit-lines, dryRun previews
│   │   │   ├── replace.rs : file-replace, sd-style regex, literal, and ast rewrites, all-or-nothing writes, edit spans for large-file diffs
│   │   │   ├── compare.rs : file-diff, git-free unified diff
│   │   │   ├── convert.rs : PDF text through pdftotext and non-web images to WebP through magick, no shell
│   │   │   └── shared.rs : item readers, touched-path extractors, per-path write locks
│   │   ├── search/
│   │   │   ├── mod.rs : fs-search handler, engine choice, match-line totalCount
│   │   │   ├── matcher.rs : regex and fancy-regex matchers, smart-case
│   │   │   ├── walk.rs : parallel walk, grep sink, budgets, match-line count
│   │   │   ├── find.rs : path-find, fd-style name, type, size, and time filters
│   │   │   ├── ast.rs : ast-grep CLI rewrite edits for file-replace mode "ast"
│   │   │   └── tests.rs : fs-search end-to-end tests
│   │   ├── git/
│   │   │   ├── mod.rs : git domain gateway
│   │   │   ├── repo.rs : git CLI runner, ancestor-walk toplevel resolution, cache
│   │   │   ├── worktree.rs : git-status, git-add
│   │   │   ├── commit.rs : git-commit, git-amend, message checks
│   │   │   └── inspect.rs : git-diff, git-show
│   │   ├── web/
│   │   │   ├── mod.rs : web domain gateway, shared field readers
│   │   │   ├── search.rs : web-search
│   │   │   ├── fetch.rs : web-fetch
│   │   │   ├── extract.rs : web-extract
│   │   │   └── download.rs : download-to-file
│   │   ├── sys/
│   │   │   ├── mod.rs : system tool domain gateway
│   │   │   └── proc.rs : proc-list, fixed System32 tasklist.exe, name and PID filters, Windows only
│   │   ├── sql/
│   │   │   ├── mod.rs : sql domain gateway
│   │   │   ├── query.rs : mysql-query handler, row and time limits capped by the config
│   │   │   ├── gate.rs : read-only statement gate
│   │   │   ├── session.rs : one cached connection, READ ONLY transaction, time limit, KILL QUERY on timeout
│   │   │   └── render.rs : result rows as JSON objects
│   │   ├── sqlite/
│   │   │   ├── mod.rs : sqlite domain gateway
│   │   │   ├── query.rs : sqlite-query handler on bundled SQLite (rusqlite, compiled from C), connection per call, interrupt watchdog for time limit and cancel, optional transaction wrap, row and time limits
│   │   │   ├── params.rs : params and namedParams binding
│   │   │   └── render.rs : result rows as JSON objects, BLOB as hex
│   │   └── redis/
│   │       ├── mod.rs : redis domain gateway
│   │       ├── command.rs : redis-command handler, config.toml targets only, limits capped by the target values
│   │       ├── gate.rs : command gate for server escape and admin changes, streaming, connection state, Lua scripting, blocking waits, MULTI pairing
│   │       ├── session.rs : serialized runs, one idle connection per target, PING before reuse, idle reaper
│   │       └── render.rs : replies as one JSON line per command
│   └── core/
│       ├── mod.rs : core module gateway, flat core::<name> re-exports
│       ├── call/
│       │   ├── mod.rs : tool-call plumbing gateway
│       │   ├── args_ref.rs : args_path argument indirection
│       │   ├── batch.rs : batch runners, worker pool, batch result format
│       │   ├── cancel.rs : tools/call cancel registry, per-thread cancel scope
│       │   └── response.rs : RawResult, response envelope, per-host output budget
│       ├── config/
│       │   ├── mod.rs : config gateway
│       │   ├── paths.rs : home expansion, path normalization
│       │   ├── settings.rs : config.toml loader ([output], [web], [mysql], [redis])
│       │   ├── redis.rs : [redis] and [redis.<name>] targets, key defaults, name rules
│       │   └── client.rs : MCP host detection, per-host result policy
│       ├── process/
│       │   ├── mod.rs : child-process gateway
│       │   ├── external.rs : git, ast-grep, tasklist, pdftotext, and magick spawn with timeouts, binary resolution, raw-byte output
│       │   └── isolate.rs : kill-able worker process for fancy-regex jobs, one idle standby worker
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
│       │   └── encoding.rs : UTF-16 and EUC-KR/CP949 decode and re-encode
│       └── web/
│           ├── mod.rs : web layer gateway
│           ├── challenge.rs : bot-challenge detection from response headers and challenge bodies
│           ├── fallback.rs : Wayback Machine snapshot fallback for challenged pages
│           ├── http.rs : HTTP client, SSRF guard, RFC 3986 URL resolution
│           ├── profile.rs : Chrome 148/149 profiles (emulation, Windows header set, custom User-Agent matching, CR/LF/NUL rejection)
│           ├── wreq_transport.rs : default wreq transport (browser emulation, coherent headers, cookie jar, decompression, streaming body cap, proxy, identity retry, sanitized errors)
│           ├── search.rs : web-search backends (Bing HTML first, DuckDuckGo HTML fallback, Google CSE on request), shared deadline budget
│           ├── search/
│           │   └── bing.rs : Bing HTML SERP client with page offsets, dependency-free `li.b_algo` parser and `ck/a` redirect decode
│           └── html.rs : HTML tree builder, text, markdown, links, and readability converters
├── tests/
│   ├── tool_matrix.rs : calls every catalog tool through dispatch
│   ├── isolation.rs : runaway fancy-regex kill and worker crash checks against the real binary
│   └── performance.rs : ignored local timing workload
├── bench/
│   └── results/ : benchmark result snapshots
├── docs/
│   ├── claude/FS.md : Claude Code routing guide
│   ├── codex/FS.md : Codex routing guide
│   ├── copilot/FS.md : GitHub Copilot routing guide
│   ├── gemini/FS.md : Gemini CLI routing guide
│   └── opencode/FS.md : OpenCode routing guide
├── .github/workflows/
│   ├── ci.yml : fmt, clippy, build, test per target, no-default-features check, MSRV 1.98 check
│   └── release.yml : per-target release archives and checksums
├── .cargo/config.toml : vendor source replacement, local linker, build environment (libclang, CMake/Ninja, C++ runtime), test environment isolation
├── .cmd/
│   ├── build.cmd : Windows release deploy, Authenticode signing
│   ├── publish.cmd : crates.io publish
│   └── sign.ps1 : release exe signing (company or local cert)
├── assets/icon/ : app icon (rust-fs-mcp.webp and -small.webp masters, build_icon.py, generated rust-fs-mcp.ico)
├── build.rs : Windows icon, VERSIONINFO and manifest, libunwind.dll copy for gnullvm
├── Cargo.toml : package metadata, dependencies, features (default web-wreq: wreq with stream, wreq-util, tokio, futures-util)
├── README.md : usage guide
└── LICENSE.md : Apache-2.0
```
