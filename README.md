# rust-fs-mcp

## Overview

1. **What it is**
    - One native Rust binary that gives an AI agent fast tools for files, search, git, the web, and databases over [MCP](https://modelcontextprotocol.io) (stdio).
    - No Node, Python, or `rg` needed.
2. **Why use it**
    - Batch first: one call reads, searches, or edits many files in parallel.
    - Safe edits: atomic writes, `dryRun` previews, kept CRLF line endings, and automatic UTF-16 and EUC-KR/CP949 handling.
    - Bounded replies: a long result is cut to fit the client's limit and says where to continue.
    - Web access with Chrome-like requests, fallbacks for refused pages, and a guard against private addresses.
3. **Supported agents**
    - Claude Code, OpenAI Codex, GitHub Copilot (VS Code and Copilot CLI), Gemini CLI, and OpenCode.
    - Other MCP clients may connect but are not supported.
4. **Language**
    - Korean version: [README-ko.md](README-ko.md)

---

## Quick Start

### 1. Install

1. **From crates.io**
    - The light build needs Rust 1.98 or newer and a C compiler. It has every tool, but no Chrome emulation for web requests.
    - The full build leaves out `--no-default-features` and also needs CMake, LLVM libclang, Git, and, on x86_64 Windows, NASM: [Build From Source](docs/development.md#build-from-source).

```bash
cargo install rust-fs-mcp --no-default-features
```

2. **Prebuilt binary**
    - Archives for Windows, macOS, and Linux (x86_64 and ARM64) are on the [releases page](https://github.com/jungho-dev/rust-fs-mcp/releases/latest), each with a `.sha256sum` file.
    - A release can be older than the version on [crates.io](https://crates.io/crates/rust-fs-mcp), so compare the version first. Releases before 0.5.7 still have the [old tool names](CHANGELOG.md#recent-changes).

### 2. Register

1. **Claude Code**

```bash
claude mcp add --scope user rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

2. **Clients with an mcpServers file**
    - The server takes no arguments. On Windows, point to `rust-fs-mcp.exe` and write the path with forward slashes.

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 3. Load The Agent Guide

1. **Purpose**
    - Each guide shows the registration for its agent and tells the agent to prefer these tools over its built-in ones. Load it from the agent's instruction file, then restart the client.
2. **Guides**
    - [Claude Code](docs/claude/FS.md): import it from `CLAUDE.md`
    - [Codex](docs/codex/FS.md): paste it into `AGENTS.md`
    - [GitHub Copilot](docs/copilot/FS.md): paste it into `.github/copilot-instructions.md`, or import it in Copilot CLI
    - [Gemini CLI](docs/gemini/FS.md): import it from `GEMINI.md`
    - [OpenCode](docs/opencode/FS.md): list it in `instructions` of `opencode.json`

---

## Tools

1. **Read and write**
    - `fs-read`: text, images, and PDF text, many files at once
    - `fs-lines`: line ranges or the last N lines
    - `fs-write`: create, overwrite, or append
2. **Edit and compare**
    - `fs-edit`: exact text replacement
    - `fs-edit-lines`: replace, insert, or delete lines
    - `fs-replace`: regex, literal, or syntax-tree replacement
    - `fs-diff`: unified diff without git
3. **Search**
    - `fs-search`: ripgrep-style content search that returns lines, file names, counts, or only the matched text
    - `fs-find`: find by name, size, time, or type
4. **Folders and paths**
    - `fs-tree`, `fs-mkdir`, `fs-info`, `fs-copy`, `fs-move`, `fs-delete`
5. **Git**
    - `git-status`, `git-diff`, `git-show`, `git-add`, `git-commit`, `git-amend`
6. **Web**
    - `web-search`: Yandex, DuckDuckGo, Seznam, or Google, without an API key
    - `web-fetch`: a page or PDF as readable text
    - `web-extract`: HTML you already have, offline
    - `web-download`: save a URL to disk
7. **Databases and processes**
    - `db-sqlite`: any SQL on a local SQLite file
    - `db-mysql`: only with a `[mysql]` section in config.toml
    - `db-redis`: only with a `[redis]` section in config.toml
    - `os-processes`: Windows only
8. **Example call**
    - Arguments, defaults, and limits of every tool: [Reference](docs/reference.md#tools).

```json
{"name": "fs-read", "arguments": {"paths": ["src/main.rs", "src/lib.rs", "Cargo.toml"]}}
```

---

## Configuration

1. **File**
    - Optional: `~/.config/rust-fs-mcp/config.toml`. Restart the server after a change.
    - All keys with comments: [config.example.toml](docs/config.example.toml); details: [Configuration](docs/reference.md#4-configuration).

```toml
[web]
browser = true # open refused and script-drawn pages in an installed Chromium-based browser

[mysql] # turns on db-mysql
host = "db.example.invalid"
user = "reader"
password_env = "SAMPLE_DB_PASSWORD" # name of an environment variable
```

2. **Optional programs**
    - `git` for the git tools, `pdftotext` for PDF text, `magick` for image conversion, and `ast-grep` for syntax-tree replacement. Every other tool works without them.

---

## Safety

1. **Local access**
    - The server reaches every path your user account can reach; there is no folder restriction.
    - Deletes are permanent, and `db-sqlite` and `db-redis` write at once. Use your client's permission rules to limit tools.
2. **Network**
    - No telemetry. The server connects only when a call needs it.
    - `web-search` sends the query to search engines, and `web-fetch` can send the address of a refused page to the Wayback Machine; `fallback: false` turns that off.
    - MySQL and Redis connections have no TLS, so use them only on a trusted network, with an account that has few rights.
    - Everything a call can contact: [Network And Privacy](docs/reference.md#network-and-privacy).

---

## More Documents

1. **Use**
    - [Reference](docs/reference.md): tools, parameters, responses, configuration, and limitations
    - [Changelog](CHANGELOG.md): recent versions, the tool names renamed in 0.5.3 and 0.5.7, and what changed since 0.4.x
2. **Development**
    - [Development](docs/development.md): build, checks, and tests
    - [Architecture](ARCHITECTURE.md): source tree
3. **License**
    - Apache-2.0: [LICENSE.md](LICENSE.md)
