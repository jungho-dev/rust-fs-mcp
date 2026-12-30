# Development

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
    - Add the target and pass `--target` on a host that can link it; the release workflow builds each target on its native runner, except `aarch64-pc-windows-msvc`, which it cross-builds on x86_64 Windows.

```bash
rustup target add aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin
```

### 4. Cargo Install

1. **SQLite math functions**
    - Set `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS` in the environment for that build when you want SQLite math functions such as `sqrt()`; `cargo install` does not read this repository's `.cargo/config.toml`, so without the variable `run-sqlite-sql` has none. The release archives include them.

---

## Checks And Tests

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
    - `.cargo/config.toml` sets `RUST_FS_MCP_CONFIG=none` and clears the output-budget variables, so `cargo test` ignores your personal config. If you deleted the file, set `RUST_FS_MCP_CONFIG=none` yourself before the tests.
    - It also sets `LIBSQLITE3_FLAGS`, which gives local builds the SQLite math functions; no test needs them.
3. **Benchmarks**
    - `bench/results/` in the repository keeps benchmark result snapshots; neither they nor the benchmark scripts are part of the crates.io package.
