# 개발 안내

## 소스에서 빌드

### 1. 요구 사항

1. **툴체인**
    - Rust 1.98 이상(edition 2024)
2. **빌드 사전 요구 사항**
    - 기본 `web-wreq` 기능은 `btls-sys`로 BoringSSL을 컴파일하므로 CMake, C·C++ 컴파일러, bindgen용 LLVM libclang이 필요하고, x86_64 Windows에서는 NASM도 필요함. `CMAKE_GENERATOR=Ninja`를 설정하면 Ninja로 빌드하며, 이때는 Ninja가 설치되어 있어야 함
    - PATH의 Git: 기본 `web-wreq` 빌드에서 `btls-sys`가 `git init`과 `git apply`로 BoringSSL 패치를 적용함(미리 컴파일하거나 미리 패치한 native BoringSSL을 설정하면 건너뜀)
    - `LIBCLANG_PATH`를 libclang이 있는 디렉터리(Windows `libclang.dll`, Linux `libclang.so`, macOS `libclang.dylib`)로 지정하며, 예를 들어 로컬 `.cargo/config.toml`의 `[env]` 절 또는 환경 변수로 설정함
    - 추적 중인 `.cargo/config.toml`은 관리자의 Windows PC용임. crates-io를 Git이 무시하는 `vendor/` 디렉터리로 치환하고 모든 호스트에 컴파일러 경로를 설정하므로, 새로 clone한 저장소에서는 빌드 전에 이 파일을 지우거나, `[source]` 테이블을 지우고 `[env]` 값을 덮어써야 함. CI는 이 파일을 지우고 crates.io에서 빌드함
    - `--no-default-features`로 빌드하면 `wreq`와 BoringSSL을 건너뛰고 `ureq` 전송만 남으며 C 컴파일러만 필요하고, CI가 `cargo check --locked --no-default-features`로 검사함
    - 빌드용으로 그 `[env]` 절은 `CC`, `CXX`, `CMAKE_GENERATOR=Ninja`, `BORING_BSSL_RUST_CPPLIB=c++`, `LIBCLANG_PATH`, `LIBSQLITE3_FLAGS`와, `x86_64_pc_windows_gnullvm` 타깃용 `CC_*`, `CXX_*`, `AR_*`, `BINDGEN_EXTRA_CLANG_ARGS_*`를 설정하며, 같은 이름의 환경 변수가 있으면 그 값이 우선함
3. **런타임**
    - git 도구를 쓸 때만 PATH의 `git` 필요
    - `replace-pattern-in-files` `mode: "ast"`를 쓸 때만 선택 설치인 `ast-grep` CLI가 PATH에 필요
    - 선택 설치인 `pdftotext`는 `read-whole-files`, `fetch-page-text`, `search-web` `fetchTop`의 PDF 텍스트에만, `magick`은 `read-whole-files`의 이미지 변환과 축소에만 필요하며, `RUST_FS_MCP_PDFTOTEXT`, `RUST_FS_MCP_MAGICK`에 절대 경로를 주거나 PATH에 둠
    - 외부 프로그램은 모두 셸 없이 실행하며 경로는 argv 항목 하나로 전달

### 2. 호스트 빌드

1. **결과물**
    - 결과물 위치: `target/release/rust-fs-mcp`(Windows는 `rust-fs-mcp.exe`)
    - 관리자 Windows PC에서는 `.cmd\build.cmd offline full`이 `vendor/`로 기본 기능 전체를 빌드하며 이것이 배포본이고, `lean`은 `--no-default-features` 빌드를 만듦(`wreq`, BoringSSL 없음); 빠진 인자는 메뉴로 물으며 Enter는 `offline`과 `lean`을 고름
    - 스크립트는 `target\staging`에서 빌드와 서명을 마친 뒤에만 실행 파일을 교체하므로 빌드 중에도 MCP 클라이언트가 이전 실행 파일을 시작할 수 있고, 아직 쓰이는 실행 파일은 `rust-fs-mcp.exe.stale-<n>`으로 이름을 바꿔 두었다가 다음 실행 때 지움

```bash
cargo build --release
```

### 3. 타깃 지정 빌드

1. **크로스 타깃**
    - 링크 가능한 호스트에서 타깃을 추가하고 `--target`을 지정, 릴리스 워크플로는 각 타깃을 해당 OS runner에서 빌드하며, `aarch64-pc-windows-msvc`만 x86_64 Windows에서 크로스 빌드함

```bash
rustup target add aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin
```

### 4. cargo install

1. **SQLite 수학 함수**
    - SQLite 수학 함수(`sqrt()` 등)가 필요하면 그 빌드의 환경 변수에 `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS`를 설정함. `cargo install`은 이 저장소의 `.cargo/config.toml`을 읽지 않으므로 변수가 없으면 `run-sqlite-sql`에 수학 함수가 없음. 릴리스 아카이브에는 들어 있음

---

## 검사와 테스트

### 1. 검사

1. **CI 검사**
    - CI가 `main`이나 `**/main` branch로의 push, 모든 pull request, 수동 실행마다 돌리는 검사

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
```

2. **타깃**
    - CI는 `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-apple-darwin`마다 해당 OS runner에서 clippy, 빌드, 테스트를 실행
    - 각 타깃 job은 runner의 `git`을 쓰고, Linux와 Windows에서는 나머지 빌드 도구(`cmake`, `ninja`, `perl`, libclang과 `LIBCLANG_PATH`를 갖춘 `clang`, `nasm`)을 설치하며 macOS 이미지에는 빌드에 필요한 도구가 이미 있음, 그다음 빌드 전에 `cargo check --locked --no-default-features`를 실행해 `ureq` 전용 빌드도 검사함
    - 타깃 job은 120분, MSRV job은 60분이 지나면 중단
    - 별도 MSRV job이 Rust 1.98.0으로 `cargo check --locked --all-targets` 실행
    - `cargo clippy --all-targets -- -D warnings`는 `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`에서 기본 기능과 `--no-default-features` 모두 경고가 없음. 메인테이너의 Windows 호스트에서는 이 타깃들을 링크 없이 검사하고, 링크와 실행은 CI가 맡음

### 2. 테스트

1. **테스트 범위**
    - 각 모듈 안의 unit test가 핵심 동작을 검증
    - `tests/tool_matrix.rs`가 항상 노출되는 catalog 도구 전부(26개, Windows는 `list-processes` 포함)를 dispatch로 호출해 catalog와 dispatcher의 일치를 확인하고, config.toml 절이 없는 `query-mysql-readonly`와 `run-redis-command`가 켜는 방법 안내 오류를 반환하는지 확인
    - MySQL 클라이언트 unit test는 테스트 전용 loopback 서버를 상대로 실행되므로 데이터베이스가 필요 없으며, Redis 클라이언트 테스트도 테스트 전용 loopback Redis 서버로 같은 방식임
    - PATH에 `ast-grep` CLI가 있으면 `replace-pattern-in-files` `mode: "ast"` 치환 테스트를 실행하고, 없으면 치환 테스트를 건너뜀
    - 인자 테스트는 모든 catalog 도구에 잘못된 키, 타입, 형태를 dispatch로 보내고, stdio 테스트는 stdin이 닫힌 뒤 서버가 종료되는지 확인
    - panic 테스트는 실제 stdio 서버 안에서 도구에 panic을 일으켜, 그 호출이 도구 이름을 담은 오류를 받는지, 뒤 호출이 계속 동작하는지, release 프로필이 unwind하는지 확인
    - `tests/isolation.rs`는 실제 stdio 서버로 확인: 폭주하는 fancy-regex 검색·치환이 제때 kill되고 같은 서버가 계속 응답하며, crash한 worker는 그 항목만 실패시키고, worker 결과가 프로세스 내 엔진과 같고, fancy 항목만 worker를 띄우며, worker는 부모가 사라지거나 예산이 지나면 종료됨
    - 유휴 대기 worker가 다음 작업을 처리하고, 작업 timeout에 kill되며, 서버와 함께 종료되는지도 확인
    - `tests/web_runtime.rs`는 실제 서버의 웹 도구를 loopback HTTP 서버 상대로 확인: 프로파일 헤더, 순수 403 재시도, 주소와 redirect 거부, 읽을 수 없는 페이지, charset, 실패하거나 취소된 다운로드, `ureq` 전송
    - `tests/sqlite_query.rs`는 임시 데이터베이스에서 `run-sqlite-sql`을 실행: 값 타입, 트랜잭션, 잠금 대기, 시간 초과, 취소, 읽기 전용 모드, 행 상한
    - `tests/process_cleanup.rs`는 실제 서버로 호출 취소, stdin 종료, 서버 강제 종료를 실행해, 도구가 시작한 프로세스가 모두 사라지고 멈춘 git 쓰기가 잠금 파일을 남기지 않는지 확인
    - 검색 엔진 파싱은 `tests/fixtures/web-search/`에 저장한 결과 페이지로 검사
2. **테스트 격리**
    - `.cargo/config.toml`이 `RUST_FS_MCP_CONFIG=none`을 설정하고 출력 예산 환경 변수를 비우므로, `cargo test`는 개인 설정을 읽지 않음. 이 파일을 지웠다면 테스트 전에 `RUST_FS_MCP_CONFIG=none`을 직접 설정함
    - 같은 파일이 `LIBSQLITE3_FLAGS`도 설정해 로컬 빌드에 SQLite 수학 함수를 넣으며, 이 함수가 필요한 테스트는 없음
3. **벤치마크**
    - 저장소의 `bench/results/`에 벤치마크 결과 스냅샷을 두며, 스냅샷과 벤치마크 스크립트는 crates.io 패키지에 들어가지 않음
