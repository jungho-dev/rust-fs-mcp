# rust-fs-mcp

## 개요

1. **소개**
    - AI 에이전트에게 로컬 파일, 검색, git, 웹 작업용 batch-first 도구 모음을 제공하는 native Rust stdio [MCP](https://modelcontextprotocol.io) 서버
    - stdin/stdout 기반 JSON-RPC로 통신하며 단일 실행 파일로 배포
    - 요청 형태는 공개 fs-mcp 계약을 따르고, 도구 이름은 0.5.3부터 이 서버가 정한 동사형 이름
2. **지원 에이전트**
    - 지원하는 MCP 호스트는 Claude Code, OpenAI Codex, GitHub Copilot(VS Code agent mode, Copilot CLI), Gemini CLI, OpenCode 5종뿐임
    - 호스트마다 `docs/<agent>/FS.md` 라우팅 가이드가 있으며, 그 밖의 MCP 클라이언트는 연결될 수는 있어도 지원 대상이 아님
3. **특징**
    - Node, Python, `rg` 런타임 불필요, PATH의 `git`은 git 도구에만, 선택 설치인 `ast-grep` CLI는 `replace-pattern-in-files` `mode: "ast"`에만, 선택 설치인 `pdftotext`, `magick`은 PDF와 웹 밖 이미지 읽기에만 필요
    - 파일, 디렉터리, 경로, 편집, 내용 검색, git, 웹, SQLite에 걸친 26개 도구에 Windows 전용 읽기 전용 프로세스 목록 `list-processes`가 더해져 Windows에서는 27개
    - 읽기 전용 `query-mysql-readonly`는 config.toml에 `[mysql]` 절이 있을 때만 노출되어 어느 OS에서나 도구가 하나 더 늘며, MySQL wire 클라이언트를 내장해 드라이버 crate가 필요 없음
    - `run-sqlite-sql`은 로컬 SQLite 파일에 어떤 SQL이든 실행하며 항상 노출되고, SQLite 엔진을 내장(`rusqlite`, C로 컴파일)하므로 `sqlite3` 프로그램이 필요 없음
    - 선택 도구 `run-redis-command`는 config.toml에 `[redis]` 또는 `[redis.<name>]` 절이 있을 때만 노출되어 어느 OS에서나 도구가 하나 더 늘며, RESP2 클라이언트를 내장해 Redis 클라이언트 crate가 필요 없음
    - `fd` 방식 경로 찾기, `sd` 방식 패턴 치환, `similar` 라이브러리 기반 unified diff를 프로세스 안에서 실행
    - Batch-first 입력: 같은 종류의 작업을 `items[]` 또는 `paths[]` 배열로 받아 병렬 실행
    - ripgrep 자체 라이브러리(`grep-searcher`, `ignore`)로 프로세스 안에서 내용 검색
    - Chrome TLS/HTTP2 프로파일, 정합성 있는 `Sec-Ch-Ua*` client hint, cookie jar, 응답 압축 해제, 선택 proxy를 갖춘 브라우저 에뮬레이션 HTTPS 전송(`wreq`)과 hop마다 검사하는 SSRF guard, tokio 없는 `ureq` fallback
    - `fetch-page-text`는 거부당한 페이지를 단계별 fallback으로 읽음: 두 번째 클라이언트 신원, Wayback Machine, 그리고 `[web]`의 `browser = true`로 켰을 때 설치된 Chromium 계열 브라우저. 이 브라우저는 창 없이 실행되며 스크립트뿐인 페이지도 엶. 호출이 접속할 수 있는 외부 서비스는 [네트워크와 개인정보](#네트워크와-개인정보)에 모두 적음
    - 클라이언트 출력 토큰 한도 아래로 크기를 제한한 단일 compact 응답 envelope
4. **문서**
    - 영어 원문: [README.md](README.md)
    - 최근 버전에서 바뀐 점: [최근 변경](#최근-변경)
    - 기존 0.4.x 호출을 깨뜨릴 수 있는 변경: [0.4.x에서 올라올 때](#04x에서-올라올-때)
    - 소스 트리: [ARCHITECTURE-ko.md](ARCHITECTURE-ko.md)
    - 에이전트 지침 파일용 라우팅 가이드: [Claude Code](docs/claude/FS.md), [Codex](docs/codex/FS.md), [GitHub Copilot](docs/copilot/FS.md), [Gemini CLI](docs/gemini/FS.md), [OpenCode](docs/opencode/FS.md)
    - 라이선스: [LICENSE.md](LICENSE.md)

---

## 최근 변경

1. **0.5.4**
    - `search-file-contents`가 파일마다 붙이는 제목을 찾은 폴더 아래의 경로(`./src/main.rs`)로 줄이고, 파일 하나를 찾으면 제목을 붙이지 않음. 폴더나 파일의 이름은 항목 줄에 이미 있음
    - 실패한 `search-web`은 바꿔 볼 엔진이 남았을 때만 엔진 변경을 권하고, 연결하지 못한 엔진의 이름을 알림
2. **0.5.3**
    - 모든 도구 이름을 동사로 시작하고 대상을 밝히는 이름으로 바꿈. 옛 이름은 없어져 `Unknown tool`로 답하므로 권한 규칙, 차단 목록, 훅 matcher, `defer`에 새 이름을 적어야 함
        1) 파일: `file-read` → `read-whole-files`, `file-read-line-range` → `read-file-lines`, `file-write` → `write-file`, `file-edit` → `replace-text-block`, `file-edit-lines` → `edit-lines-by-number`, `file-replace` → `replace-pattern-in-files`, `file-diff` → `compare-two-files`
        2) 폴더와 경로: `dir-create` → `create-folder`, `dir-list` → `show-folder-tree`, `path-copy` → `copy-path`, `path-move` → `move-path`, `path-remove` → `delete-path-permanently`, `path-stat` → `get-path-info`
        3) 검색: `fs-search` → `search-file-contents`, `path-find` → `find-paths-by-attributes`
        4) git: `git-status` → `show-git-status`, `git-diff` → `show-git-diff`, `git-show` → `show-git-revision`, `git-add` → `stage-git-changes`, `git-commit` → `commit-git-staged`, `git-amend` → `amend-git-commit`
        5) 웹: `web-search` → `search-web`, `web-fetch` → `fetch-page-text`, `web-extract` → `convert-html-to-text`, `download-to-file` → `download-url-to-file`
        6) DB와 프로세스: `sqlite-query` → `run-sqlite-sql`, `mysql-query` → `query-mysql-readonly`, `redis-command` → `run-redis-command`, `proc-list` → `list-processes`
    - 인자와 결과는 그대로임. 아래 항목은 새 이름으로 적음
    - 읽기, 검색, 쓰기, 폴더 트리 도구의 설명이 한 단계에 필요한 것을 한 호출에 모두 담고, 폴더 목록보다 검색을 먼저 하도록 안내함
3. **0.5.2**
    - 도구 설명에 대신하는 명령, 묶음 호출법, 실패 조건, 더 맞는 이웃 도구를 적고, 이름만으로 뜻을 알기 어려운 매개변수에 설명을 붙임
    - 읽기, 검색, 편집(`replace-pattern-in-files` 제외), 쓰기, `get-path-info` 도구에서 `root`로 한 호출의 상대 경로 전체에 기준 폴더를 한 번만 지정
    - `search-file-contents`가 `beforeLines`, `afterLines`를 받고, 잘린 결과는 전체 매치 줄 중 몇 줄을 보여 줬는지 알림. 이때 `totalCount`는 전체 수이며, 하한값이면 `totalAtLeast: true` 표시
    - 잘린 `find-paths-by-attributes` 결과는 보여 준 항목 수와, 알 수 있으면 전체 일치 수를 알림
    - `get-path-info`는 수정 시각을 본문에 로컬 시간으로 표시. `modified`, `isDirectory`, `isSymlink`, `linkTarget`, `targetError` 필드는 없어졌으므로 이를 읽는 스크립트는 수정 필요
    - 고쳐서 실행하는 인자 실수 추가: `-A`, `-B`, `-C`, 목록 자리에 온 문자열 하나, `run-sqlite-sql`의 `path` 대신 쓴 `database`
    - `create-folder`와 `copy-path`는 더 이상 `anthropic/alwaysLoad`로 표시하지 않음
4. **0.5.1**
    - `fetch-page-text`, `search-web`, `read-whole-files`의 `isUrl`이 `pdftotext`로 PDF 본문을 읽음
    - 손상된 로그처럼 NUL byte가 섞인 텍스트를 바이너리로 거부하지 않고 검색하고 읽음
    - 한 작업 트리에 대한 git 쓰기는 차례로 실행하고, `commit-git-staged`가 git 프로세스를 더 적게 띄움
    - 프로토콜 버전 `2025-11-25` 지원
5. **0.5.0**
    - 0.4.16 다음 버전. 기존 호출에 영향을 주는 변경은 [0.4.x에서 올라올 때](#04x에서-올라올-때) 참고

---

## 0.4.x에서 올라올 때

1. **소스에서 빌드**
    - 빌드에는 Rust 1.98 이상이 필요함. 0.4.16은 1.88로 빌드됨
    - 기본 빌드는 BoringSSL을 컴파일하므로 CMake, LLVM libclang, Git이 필요하고, x86_64 Windows에서는 NASM도 필요함. 자세한 내용은 [소스에서 빌드](#소스에서-빌드) 참고
    - `cargo install rust-fs-mcp --no-default-features`는 가벼운 빌드. 위 도구가 모두 필요 없고 전처럼 C 컴파일러만 있으면 됨
    - 가벼운 빌드에는 Chrome TLS·HTTP/2 에뮬레이션, cookie jar, `br`·`deflate`·`zstd` 압축 해제, `[web]`의 `proxy`·`profile`·`identity_retry`가 없음. 모든 도구와 `fetch-page-text`의 모든 fallback 단계는 그대로 있음
    - 릴리스 아카이브에는 빌드 도구가 필요 없음
2. **인자**
    - 모든 호출은 실행 전에 도구 스키마로 검사함. 모르는 키, 잘못된 타입, 없는 옵션 값, 빠진 필수 값은 무시하지 않고 `Nothing ran: ...`으로 거부하며, 항목 하나가 틀려도 batch 전체가 실행되지 않음
    - 본문과 그 파일(`content`와 `content_path` 등)을 함께 보내거나, `tail_lines`를 1보다 큰 `start_line`과 함께 쓰면 오류
3. **파일과 편집**
    - `move-path`는 `force: true`가 없으면 이미 있는 목적지를 거부함. 예전에는 말없이 덮어씀
    - 마지막 줄을 넘는 위치에 `after: true`를 쓴 `edit-lines-by-number`는 오류. 예전에는 끝에 덧붙임
    - `mode: "append"`를 쓴 `write-file`은 글을 파일의 기존 인코딩과 줄바꿈 형식으로 바꿔 쓰며, 그 인코딩으로 표현할 수 없는 문자가 있거나 UTF-8, UTF-16, EUC-KR로 올바르게 읽히지 않는 파일에 ASCII가 아닌 글을 덧붙이면 오류. 예전에는 어떤 파일에든 UTF-8 바이트를 덧붙임
    - 도구가 읽은 뒤 디스크에서 파일이 바뀌었으면 쓰기가 실패함
    - `replace-pattern-in-files`와 `search-file-contents`의 `wordMatch`는 `rg -w` 규칙을 따르므로, `--flag`나 `@Autowired`처럼 기호로 시작하거나 끝나는 패턴도 일치함
    - `mode: "ast"`를 쓴 `replace-pattern-in-files`는 패턴이 잡지 않은 치환 변수를 거부함. 예전에는 그 자리를 빈 글로 씀
    - `compare-two-files`는 NUL 바이트가 든 글을 UTF-16이 아니면 거부함. 예전에는 디코딩할 수 없는 글만 거부함
    - `show-folder-tree`는 링크도 `name@`으로 나열함. 예전에는 링크를 뺌
4. **검색**
    - 줄바꿈(`\n`)이 꼭 필요한 `search-file-contents` 패턴에는 `multiline: true`가 있어야 하며, 없으면 0건이 아니라 오류
    - `maxResults`는 문맥 줄을 빼고 매치만 세며, 남는 매치는 경로순으로 앞선 것
    - `search-file-contents`의 `maxResults: 0`은 오류. 예전에는 빈 결과를 반환함
5. **Git**
    - `paths`, `filesToStage`, `filePath`는 저장소 루트가 아니라 넘긴 `path` 기준으로 읽으며, 루트 기준으로만 있는 이름은 거부함
    - `staged: true`를 쓴 `show-git-diff`는 revision을 하나만 받으며, 두 개나 범위를 주면 오류
    - `paths: []`를 쓴 `stage-git-changes`는 오류. 예전에는 `path` 아래 전부를 stage했으며, `paths` 없이 부르면 지금도 그렇게 동작함
    - `stage-git-changes`, `commit-git-staged`, `amend-git-commit`은 `core.worktree`나 `GIT_WORK_TREE`가 다른 곳을 가리키는 저장소를 거부함
6. **웹**
    - `search-web`에는 `page` 옵션과 `bing` 엔진이 없음. `engine`은 `auto`, `google`, `duckduckgo`, `yandex`, `seznam` 중 하나
    - `fetch-page-text`는 PDF가 아닌 바이너리 본문과 읽을 내용이 없는 페이지를 오류로 돌려주고, `isUrl`을 쓴 `read-whole-files`는 2xx가 아닌 상태와 봇 챌린지도 오류로 돌려줌. 예전에는 내용으로 돌려줌
    - 로그인 페이지로 가는 redirect는 이제 성공으로 치지 않음: `fetch-page-text`는 fallback 단계를 시작하고, `fetchTop`, `download-url-to-file`, `isUrl`을 쓴 `read-whole-files`는 오류를 돌려줌
    - 사이트가 거부하면 `fetch-page-text`는 두 번째 클라이언트로 한 번 더 요청한 뒤 Wayback Machine에 묻고, `fallback: false`가 이 단계를 모두 끔. 설치된 브라우저는 `[web]`에 `browser = true`가 있을 때만 이 단계에 들어감
    - `download-url-to-file`은 봇 챌린지나 로그인 페이지가 아닌 2xx 응답을 비어 있지 않은 본문까지 온전히 받았을 때만 쓰며, 오류 페이지나 빈 다운로드는 거부함
    - 공개 페이지가 loopback으로 요청을 redirect할 수 없음
7. **데이터베이스**
    - `query-mysql-readonly`는 시퀀스 변경, 더 많은 복제 대기 함수, 서버 상태를 바꾸는 플러그인 함수, 따옴표 밖 제어 문자도 거부함
    - `run-sqlite-sql`은 서버 프로세스 전체를 바꾸는 `PRAGMA`에 값을 주면 거부함
    - `run-redis-command`는 `SAVE`, `SWAPDB`, `CLIENT PAUSE`, `CLIENT UNPAUSE`, `ACL LOG RESET`, ACL 사용자 변경도 거부함
8. **프로토콜과 결과**
    - JSON-RPC 배열은 클라이언트가 `2025-03-26`으로 협상했을 때만 배열로 응답함
    - 쓰기 도구의 성공 항목은 짧은 한 줄로 돌아오고 lossless 모드에서는 `[meta]` 필드가 없으므로, 그 줄을 파싱하는 스크립트는 고쳐야 함
    - `list-processes`의 텍스트는 헤더 줄 위에 `200 of 340 processes` 같은 개수 줄로 시작함
    - `tools/list`는 `args_path`, `content_offset`처럼 드물게 쓰는 키를 싣지 않으며, 그 키를 보내는 호출은 전과 같이 동작함

---

## 빠른 시작

### 1. 다운로드

1. **릴리스 아카이브**
    - [최신 릴리스](https://github.com/jungho-dev/rust-fs-mcp/releases/latest)에서 플랫폼에 맞는 아카이브를 받음
    - 직접 URL 형식: `https://github.com/jungho-dev/rust-fs-mcp/releases/download/<tag>/rust-fs-mcp-<target>.zip`
    - 릴리스는 [crates.io](https://crates.io/crates/rust-fs-mcp)의 버전보다 오래된 것일 수 있으므로 태그를 먼저 비교하고, 더 새 버전이 필요하면 5번 항목처럼 소스에서 빌드함
2. **Windows 타깃**
    - `x86_64-pc-windows-msvc`
    - `aarch64-pc-windows-msvc`
3. **macOS 타깃**
    - `x86_64-apple-darwin` (Intel)
    - `aarch64-apple-darwin` (Apple Silicon)
4. **Linux 타깃**
    - `x86_64-unknown-linux-gnu`
    - `aarch64-unknown-linux-gnu`
5. **crates.io**
    - 소스에서 빌드하려면 `cargo install rust-fs-mcp`를 실행함. Rust 1.98 이상과 [소스에서 빌드](#소스에서-빌드)에 적은 빌드 도구가 필요하며, `--no-default-features`는 그 대부분 없이 빌드함
    - SQLite 수학 함수(`sqrt()` 등)가 필요하면 그 빌드의 환경 변수에 `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS`를 설정함. `cargo install`은 이 저장소의 `.cargo/config.toml`을 읽지 않으므로 변수가 없으면 `run-sqlite-sql`에 수학 함수가 없음. 릴리스 아카이브에는 들어 있음

### 2. 검증

1. **체크섬**
    - 아카이브마다 같은 이름의 `<archive>.sha256sum` 파일이 함께 올라감
    - 압축을 풀기 전에 해시를 확인함

```bash
# macOS, Linux
shasum -a 256 -c rust-fs-mcp-x86_64-unknown-linux-gnu.zip.sha256sum
```

```powershell
# Windows PowerShell: 해시가 같으면 True 출력
$zip = ".\rust-fs-mcp-x86_64-pc-windows-msvc.zip"
(Get-FileHash -Algorithm SHA256 $zip).Hash -eq (Get-Content "$zip.sha256sum" -Raw).Split(" ")[0]
```

### 3. 등록

1. **서버 명령**
    - 서버는 인자를 받지 않으므로 클라이언트에는 실행 파일의 절대 경로만 지정함
    - 실행 파일은 내부용 `--isolated-worker` 플래그도 받지만, 서버가 자기 fancy-regex worker와 서버가 강제 종료될 때 외부 도구를 끝내는 감시 프로세스를 띄울 때만 쓰므로 클라이언트 설정에는 절대 넣지 않음
    - Windows에서는 `rust-fs-mcp.exe`를 가리키고, JSON 안에서는 forward slash를 쓰거나 backslash를 escape함
2. **JSON 설정**
    - Claude Code, Claude Desktop 등 대부분의 MCP 클라이언트가 이 `mcpServers` 형태를 받음

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 4. Claude Code 등록

1. **CLI 명령**
    - `claude mcp add`로 JSON 편집 없이 등록 가능, `--scope user`면 모든 프로젝트에서 사용

```bash
claude mcp add --scope user rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

### 5. 확인

1. **재시작**
    - 클라이언트를 재시작하면 26개 도구가 `tools/list`에 나타나고(Windows는 `list-processes`까지 27개), config.toml에 `host`와 `user`를 갖춘 `[mysql]` 절이 있으면 `query-mysql-readonly`가, `host`를 갖춘 `[redis]` 또는 `[redis.<name>]` 절이 있으면 `run-redis-command`가 각각 하나 더 나타남
2. **프로토콜과 실행 중인 호출**
    - `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25` 중에서 자동 협상하고, 그 밖의 버전을 요청한 클라이언트에는 `2025-11-25`를 제안하므로 클라이언트에 버전 설정 불필요
    - `ping`은 빈 결과를 반환하고, `logging/setLevel`은 MCP 표준 로그 레벨을 받음
    - `notifications/cancelled`를 받으면 해당 호출의 `search-file-contents`·`find-paths-by-attributes` 탐색을 멈추고, fancy-regex 워커를 종료하고, MySQL·Redis·SQLite·웹 호출을 끝내며, 응답을 보내지 않음
    - 호출 취소, 시간 초과, 서버 종료는 외부 도구가 시작한 프로세스도 모두 멈춤: `git`, `ast-grep`, `pdftotext`, `magick`, 브라우저
    - 멈춘 `stage-git-changes`나 `commit-git-staged`는 잠금 파일을 남기지 않음. 취소된 `commit-git-staged`는 아무것도 바꾸지 않거나, 온전한 커밋과 최신 인덱스를 남기며, 이미 만들어진 커밋은 결과로 알림
    - 파일 쓰기는 중간에 멈추지 않음: 취소된 쓰기 도구는 쓰기를 끝까지 마침. 예외는 계획 단계에서 취소되면 아무것도 쓰지 않는 fancy-regex `replace-pattern-in-files`와, 취소되면 목적지를 그대로 두는 `download-url-to-file`
    - 클라이언트가 stdin을 닫으면 실행 중인 호출을 1초 기다리고, Windows의 Claude Code면 0.3초 뒤 서버를 끝내므로 0.1초만 기다림. 그 뒤 남은 호출을 취소하고 종료하며, 파일을 쓰는 중인 호출만 더 기다림
    - 동시에 실행하는 호출은 최대 64개이고, 요청 크기 합이 64 MiB 안이면 256개까지 더 대기함. 그다음 호출은 `Server busy`를 담은 오류 `-32000`을 받음
    - JSON-RPC 배열은 `2025-03-26`으로 협상했을 때만 배열로 응답하고, 다른 버전이거나 잘못된 메시지면 오류 `-32600`을 반환
    - JSON으로 해석할 수 없는 요청 줄은 아무것도 실행하지 않고 오류 `-32700`을 반환하며, 요청의 id를 읽을 수 있으면 그 id를 담음
    - 도구 안에서 난 panic은 그 호출만 오류 `-32603`으로 끝내고(병렬 batch에서는 그 항목만 오류) 서버는 계속 실행됨. 호출이 그 전에 바꾼 것은 되돌리지 않으므로 재시도하기 전에 확인
    - stack overflow나 메모리 부족은 여전히 서버를 끝냄
3. **에이전트 라우팅**
    - 에이전트별 라우팅 가이드를 지침 파일에서 불러오면, 에이전트가 내장 도구보다 이 도구를 먼저 씀
        1) Claude Code: [docs/claude/FS.md](docs/claude/FS.md), `CLAUDE.md`에서 import
        2) Codex: [docs/codex/FS.md](docs/codex/FS.md), `AGENTS.md`에 붙여 넣음
        3) GitHub Copilot: [docs/copilot/FS.md](docs/copilot/FS.md), VS Code는 `.github/copilot-instructions.md` 또는 `*.instructions.md` 파일에 붙여 넣고, Copilot CLI는 `@FS.md`로 import
        4) Gemini CLI: [docs/gemini/FS.md](docs/gemini/FS.md), `GEMINI.md`에서 import
        5) OpenCode: [docs/opencode/FS.md](docs/opencode/FS.md), `opencode.json`의 `instructions` 배열에 등록

---

## 도구

### 1. 목록

1. **파일과 디렉터리**
    - `read-whole-files`, `read-file-lines`, `write-file`, `create-folder`, `show-folder-tree`
2. **경로와 편집**
    - `copy-path`, `move-path`, `delete-path-permanently`, `get-path-info`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`, `compare-two-files`
3. **검색**
    - `search-file-contents`, `find-paths-by-attributes`
4. **Git**
    - `show-git-status`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`, `show-git-diff`, `show-git-revision`
5. **웹**
    - `search-web`, `fetch-page-text`, `convert-html-to-text`, `download-url-to-file`
6. **데이터베이스**
    - `query-mysql-readonly`, config.toml에 `host`와 `user`를 갖춘 `[mysql]` 절이 있을 때만 노출
    - `run-sqlite-sql`, 항상 노출
    - `run-redis-command`, config.toml에 `host`를 갖춘 `[redis]` 또는 `[redis.<name>]` 절이 있을 때만 노출
7. **프로세스**
    - `list-processes`, Windows에서만 노출
8. **Annotation**
    - 모든 도구는 사람이 읽는 `title`(예: `Stage Git Files`)을 최상위와 `annotations.title`에 함께 가짐
    - `readOnlyHint: true`: `read-whole-files`, `read-file-lines`, `show-folder-tree`, `search-file-contents`, `find-paths-by-attributes`, `get-path-info`, `compare-two-files`, `list-processes`, `show-git-status`, `show-git-diff`, `show-git-revision`, `search-web`, `fetch-page-text`, `convert-html-to-text`
    - `destructiveHint: true`: `write-file`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`, `move-path`, `delete-path-permanently`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`, `download-url-to-file`
    - `destructiveHint: false`: `create-folder`, `copy-path`
    - `stage-git-changes`는 `all: true`가 삭제까지 stage하고 경로 지정 add가 일부만 stage한 hunk를 덮어쓰므로 파괴적 도구로 분류
    - `openWorldHint: true`: `read-whole-files`(`isUrl` 읽기), `search-web`, `fetch-page-text`, `download-url-to-file`, 나머지 도구는 모두 `false`
    - `query-mysql-readonly`는 노출될 때 `readOnlyHint: true`, `openWorldHint: false`를 선언
    - `run-sqlite-sql`과 `run-redis-command`는 노출될 때 `readOnlyHint: false`, `destructiveHint: true`, `openWorldHint: false`를 선언하며, 둘 다 `anthropic/alwaysLoad`는 없음
    - `_meta` `anthropic/alwaysLoad: true`는 Claude Code처럼 스키마를 미루는 호스트가 `ToolSearch` 뒤로 미루지 않고 처음부터 노출하는 도구를 표시: `read-whole-files`, `read-file-lines`, `write-file`, `show-folder-tree`, `delete-path-permanently`, `get-path-info`, `replace-text-block`, `edit-lines-by-number`, `search-file-contents`, `find-paths-by-attributes`, `compare-two-files`, `show-git-status`, `show-git-diff`, `show-git-revision`, `search-web`, `fetch-page-text`, `convert-html-to-text`, `download-url-to-file`, Windows에서는 `list-processes`까지(Windows 19개, 그 밖 OS 18개)
    - config.toml의 `[tools]` `defer`로 이 집합에서 도구를 뺄 수 있으며, 뺀 도구도 목록에 남고 호출할 수 있음
    - 실사용이 거의 없는 키(`search-file-contents`의 `encoding`, `wordMatch`, `fetch-page-text`의 `fallback`, `maxBytes` 등)는 `tools/list` 스키마에서 빠지지만 보내면 그대로 받음

### 2. 파일과 디렉터리

1. **read-whole-files**
    - 텍스트, 바이너리, 이미지, 디렉터리 대상을 병렬로 읽음
    - `paths[]`는 대상 전체를 읽고, `items[]` 항목마다 선택적 `offset`/`length` 구간(텍스트는 문자 단위) 지정 가능하며, 끝을 넘는 `offset`에는 파일의 글자 수를 알려 줌
    - 전원 차단으로 손상된 로그처럼 NUL 바이트 구간이 섞인 텍스트는 `search-file-contents`가 검색하는 파일이면 텍스트로 읽음. NUL 하나를 공백 하나로 보여 `offset`과 `startLine`이 파일과 맞고, 반환한 글의 NUL 수는 `nulBytesShownAsSpaces`로 알려 줌
    - `allowMissing: true`를 호출 전체나 `items[]` 항목 하나에 주면 없는 경로를 실패 대신 없음으로 보고
    - `isUrl: true`면 공유 웹 클라이언트로 HTTP/HTTPS URL을 가져와 읽을 수 있는 텍스트 페이지나 PDF의 텍스트만 돌려줌: 2xx가 아닌 상태, 봇 챌린지, 로그인 페이지로 가는 redirect, 그 밖의 바이너리, 빈 본문은 오류이며, 도움이 되는 경우 `fetch-page-text`나 `download-url-to-file`을 쓰라고 알려 줌
    - 이미지: `png`, `jpg`, `gif`, `webp`는 image 블록으로 반환하고, `avif`, `heic`, `heif`, `bmp`, `tif`, `tiff`, `ico`, `jxl`은 `magick`으로 lossless `webp`로 변환(최대 2000x2000, lossless 결과가 3.5 MB를 넘으면 quality 90으로 다시 변환). 5 MB를 넘는 `png`, `jpg`, `gif`, `webp` 원본도 같은 방식으로 축소하고(`downscaledFrom`에 원본 크기), `magick`이 없으면 원본 그대로 보냄. 이 네 가지 이름의 파일은 이름이 아니라 첫 바이트로 형식을 정하며, 이름만 이미지인 파일은 텍스트나 바이너리로 읽음
    - 한 호출의 이미지 합계가 9,000,000 byte를 넘는 동안 가장 큰 원본부터 한 번에 최대 4개씩 같은 방식으로 축소
    - PDF: `pdftotext` 텍스트를 반환하며, `items[].pages`는 `"N"` 또는 `"N-M"`(1-based)을 받고, 쪽마다 `--- page N ---` 줄로 시작하며, PDF가 아닌 파일에 `pages`를 주면 오류
    - `isUrl: true`로 읽은 PDF 주소도 같은 쪽별 텍스트를 주고 `pages`, `offset`, `length`를 받음. 다운로드와 텍스트 추출이 20초를 나눠 쓰며, `pdftotext`가 없거나 PDF에 텍스트가 없으면 `download-url-to-file`과 사유를 알려 주는 오류
    - `magick`, `pdftotext`는 `RUST_FS_MCP_MAGICK`, `RUST_FS_MCP_PDFTOTEXT`(절대 경로), 그다음 `PATH`의 절대 경로 항목 순으로 찾으며, 셸 없이 파일 경로를 argv 항목 하나로 넘겨 실행하고 60초가 지나면 멈춤
2. **read-file-lines**
    - 1-based 줄 범위(`start_line`, 선택 `line_count`)를 줄 번호와 함께 스트리밍으로 반환
    - `tail_lines`는 마지막 N줄을 실제 1-based 줄 번호와 함께 반환하고 `totalLines`, `startLine`을 덧붙임(셸 `tail -n`), `line_count`보다 우선하며 1보다 큰 `start_line`과 같이 쓰면 오류
    - 파일 끝을 넘는 `start_line`은 `[no line N: the file has M lines]`를, 빈 파일은 `[the file is empty: 0 lines]`를 반환
3. **write-file**
    - 덮어쓰기 또는 이어쓰기(`mode`), 큰 내용은 `content_path`로 전달 가능
    - 이어쓰기는 파일의 기존 인코딩과 줄바꿈 형식을 따르며, 그 인코딩으로 표현할 수 없는 문자가 있거나 UTF-8, UTF-16, EUC-KR로 올바르게 읽히지 않는 파일에 ASCII가 아닌 글을 덧붙이면 아무것도 쓰지 않고 오류
    - 덮어쓰기는 UTF-8로 쓰며, 그래서 16 MiB 이하 텍스트 파일의 인코딩이나 줄바꿈 형식이 바뀌면 응답에 `EUC-KR -> UTF-8, CRLF -> LF`처럼 표시
    - 같은 파일에 쓰는 호출(`write-file`, `replace-text-block`, `edit-lines-by-number`, `replace-pattern-in-files`)은 서로 다른 서버에서 오거나 다른 링크로 접근해도 하나씩 실행되어 변경이 유실되지 않음. 30초 넘게 기다리면 오류이고, `dryRun` 미리보기는 잠그지 않음
    - 읽은 뒤 쓰기 전에 다른 프로그램이 파일을 바꾸면 `the file changed on disk after it was read; nothing was written, retry`로 실패
    - 쓰기는 파일을 한 번에 원자적으로 교체하며 권한(ACL), 속성, 대체 데이터 스트림, 생성 시각을 유지. Windows에서 디스크 부하가 크면 교체하는 수십 밀리초 동안 다른 프로그램에 "파일 없음"이 나올 수 있으나 내용은 사라지지 않으며, 다시 열면 열림
    - 하드 링크가 있거나 시스템이 교체를 막는 파일은 제자리에 써서 링크를 유지하며, 그 쓰기가 실패하면 새 내용 전체가 담긴 파일을 오류에 표시
    - 강제 종료된 서버는 `*.fsmcp.tmp` 파일을 남길 수 있으며, 같은 폴더의 다음 쓰기가 10분이 지났고 원본이 있는 것만 지움. `*.kept.fsmcp.tmp` 파일은 지우지 않음. 삭제 권한이 없는 폴더에서는 쓰기는 되지만 이런 파일이 남음
    - 파일 이름은 파일 시스템 한도(NTFS는 255자)까지 쓸 수 있고, `name:stream`은 그 대체 데이터 스트림에 바로 씀
4. **create-folder**
    - 디렉터리 하나 또는 여러 개 생성
5. **show-folder-tree**
    - `depth`, `maxEntries`, `includeFiles`, `excludePatterns`, `allowMissing`로 디렉터리 나열
    - 대상 경로가 그 안이 아니면 `node_modules/`, `target/`, `.git/`을 기본으로 숨기고, `noDefaultExcludes: true`면 함께 나열
    - 링크는 `name@`으로 표시하고 그 안으로 들어가지 않으며, `includeFiles: false`면 폴더 링크와 끊어진 링크만 표시
    - 읽을 수 없는 하위 폴더는 마지막 `[not listed: ...]` 줄에 이름을 적고, 나머지는 그대로 나열
    - 빈 목록은 기본으로 숨긴 폴더를 `[0 entries, but node_modules/ hidden by default (noDefaultExcludes: true)]`처럼 알려 줌
6. **레거시 인코딩**
    - 읽기와 편집은 UTF-16(BOM), EUC-KR/CP949를 자동 디코딩하고 편집 결과를 원래 인코딩으로 다시 쓰며, 그 인코딩으로 표현할 수 없는 문자가 있으면 아무것도 쓰지 않고 그 문자를 알려 주는 오류
    - BOM 없는 UTF-16 파일도 NUL 바이트의 75% 이상이 같은 바이트 위치(짝수 또는 홀수)에 있고 디코딩한 텍스트에 NUL이나 제어 문자가 없으면 디코딩
    - `show-git-diff`와 `show-git-revision`도 EUC-KR/CP949 파일 내용을 디코딩
    - 감지한 인코딩은 `encoding`으로 보고

### 3. 경로와 편집

1. **copy-path, move-path, delete-path-permanently**
    - 복사, 이동·이름 변경, 삭제를 실행하며, 볼륨을 넘는 이동은 복사한 뒤 원본을 지움
    - `copy-path`와 `delete-path-permanently`는 디렉터리에 필수인 `recursive`와 `force`를 받으며, `force`면 복사는 기존 목적지에 덮어쓰고 삭제는 없는 경로를 허용하며, 기존 디렉터리 위로 복사하면 합쳐지고 그 안의 다른 파일은 남음
    - `move-path`는 `recursive`가 필요 없고, 목적지가 이미 있으면 거부하고 `force: true`면 교체하지만 비어 있지 않은 디렉터리는 실패하며, 대소문자만 바꾸는 이름 변경은 `force` 없이도 동작
    - 볼륨을 넘는 이동은 목적지 옆에 전체 복사를 마친 뒤에 원본을 지우며, 링크가 든 디렉터리는 링크 이름을 알리고 거부함. 읽기 전용 파일과 폴더도 옮기고 읽기 전용 상태를 유지함
    - 이때 복사한 항목만 원본에서 지우므로, 그사이 다른 프로그램이 원본에 추가한 파일은 그대로 남고 원본을 완전히 지우지 못했다는 오류로 알림
    - 서로 독립된 경로는 병렬로, 겹치는 경로는 순차로 실행
    - `copy-path`는 경로를 자기 자신이나 자기 하위 경로로 복사하는 요청을 거부하고, 복사한 디렉터리 안의 링크는 건너뛰며 이름과 개수(`skippedLinks`)를 결과에 표시
    - `delete-path-permanently`에 링크를 주면 링크만 지우고 대상은 남김
    - 하위까지 지우다가 중간에 실패하면 `N of M entries were removed, K are left`로 알려 줌
2. **get-path-info**
    - 여러 경로의 메타데이터를 한 번에 반환하며, 대상에 닿을 수 없는 링크는 대상 경로와 오류를 함께 보고
    - `lines: true`는 일반 파일에 `lineCount`, `crlfLines`, `lfLines`, `finalNewline`, `encoding`(앞 64 KiB로 감지)을 더해 셸 `wc -l`, `file`을 대신하며, 앞 8 KiB에 NUL이 있는 파일은 대신 `binary: true`를 보고하되, UTF-16으로 보이거나 `search-file-contents`가 읽는 것처럼 NUL 구간이 섞인 텍스트면 제외
    - `hash: "sha256"`은 `sha256`(소문자 hex, 바이너리 파일 포함)을 더해 셸 `sha256sum`을 대신
    - 두 옵션 모두 파일을 64 KiB 단위로 스트리밍
3. **replace-text-block**
    - 정확한 블록 치환(`old_string` → `new_string`) 적용
    - `old_string`이 정확히 `expected_replacements`회(기본 1) 일치해야 하며, 아니면 일치한 줄 번호와 함께 실패하고 아무것도 바꾸지 않음
    - 빈 `old_string`은 거부
    - `replace_all: true`는 `expected_replacements`가 없을 때 모든 일치를 교체하며, 둘 다 있으면 `expected_replacements`가 우선
    - `old_string`을 찾지 못하면 오류가 파일에 실제로 있는 내용을 알려 줌:
        1) `new_string is already present at line N`;
        2) `lines A-B match except for whitespace`;
        3) `closest text is line N` 또는 `lines A-B`와 서로 다른 글자;
        4) `ambiguous: N places are equally near` 또는 `no similar line found`.
    - 대상이 한 곳으로 분명하면 오류 끝에 바로 쓸 수 있는 재시도 방법이 붙으며, 줄 번호를 채운 `edit-lines-by-number` 또는 `old_string`으로 보낼 정확한 텍스트임
    - 여러 줄 `new_string`은 파일의 우세한 줄바꿈 형식을 따름
4. **edit-lines-by-number**
    - `start_line`부터 `end_line`까지(1-based, `end_line` 기본값은 `start_line`)를 `replacement`로 치환하며, 빈 `replacement`는 그 줄을 삭제하고 `after: true`는 대신 `end_line` 뒤에 삽입하되 파일 끝을 넘는 줄이면 오류
    - `expected_lines`는 파일 줄 수가 다르면 편집을 거부하되, 값이 선택한 범위의 길이와 같으면 통과
    - 새 줄은 파일의 우세한 줄바꿈 형식을 따르고 나머지 줄은 원래 형식을 유지하며, 마지막 줄 개행이 없던 파일은 없는 그대로 둠
5. **dryRun**
    - `replace-text-block`, `edit-lines-by-number` 항목은 `dryRun`(기본 `false`)을 받으며, 모든 검증과 인코딩 단계를 실행하고 쓰기만 건너뜀
    - 결과는 `Would edit ...`와 unified diff, 내용이 같으면 `No changes`, 줄바꿈만 바뀌면 `eolChanged`와 함께 `Only line endings would change`
    - `dryRun` 항목이 하나라도 있는 batch는 모든 항목을 전체 multi-line 출력으로 보여 줌
6. **replace-pattern-in-files**
    - `sd` 방식으로 파일 안의 정규식 또는 리터럴 찾아 바꾸기 실행, 항목 하나가 `file_path` 하나이며 `replacement`는 필수이고 `""`면 일치 부분 삭제
    - `mode: "regex"`(기본)는 항상 multi-line이고 `ignoreCase: true`가 아니면 대소문자를 구분하며, `search-file-contents`와 달리 smart-case가 아님, `dotAll`, `wordMatch`는 선택
    - look-around와 backreference는 fancy-regex로 전환되며, 잘못된 정규식은 리터럴 fallback 없이 오류
    - 항목마다 `timeout_ms`(기본 25000, 최대 86400000)를 받으며, 파일은 64 MiB, 결과는 256 MiB까지 처리함
    - fancy-regex 항목은 kill 가능한 worker 프로세스에서 실행되며 찾는 즉시 일치 구간을 스트리밍하므로 결과 상한과 `maxReplacements`만 적용됨, worker는 항목의 `timeout_ms`에 kill되고, kill이나 worker crash는 그 항목을 실패시키고 아무것도 쓰지 않으며 서버는 계속 동작
    - 치환 문자열은 `$1`, `${1}`, `${name}`, `$$`를 확장하고, 모호한 `$1a`/`$1_x`와 없는 group 참조는 거부하며, 반복되는 group은 look-around 패턴에서도 마지막 반복 값을 담음
    - 치환 문자열의 줄바꿈은 파일의 우세한 형식을 따르되, `mode: "ast"`가 아닌 모드에서 패턴이 줄 끝(`\n`, `\r`, `\R`)을 직접 지정하면 그대로 두며, LF로 쓴 여러 줄 리터럴 패턴은 CRLF 파일에서도 일치
    - `\n`만 쓴 정규식이 CRLF 파일에서 아무것도 찾지 못하면 `write \r?\n for \n` 안내를 붙임
    - `mode: "literal"`은 줄바꿈 형식 말고는 치환 문자열을 그대로 넣고, `mode: "ast"`는 ast-grep 패턴과 template으로 다시 쓰며 중첩 일치는 `ast-grep -U`처럼 가장 바깥 것만 남김
    - `ast` 모드의 `lang`은 파일 확장자와 관계없이 적용되며, 파일이 `lang`으로 파싱되지 않으면 아무것도 쓰지 않고 오류에 줄 번호를 표시
    - `ast` 치환 문자열에는 패턴이 잡은 변수만 쓸 수 있음. 그 밖의 변수와 모든 `$_NAME`은 ast-grep이 그 자리를 빈 글로 만들기 때문에 아무것도 쓰기 전에 거부함
    - `maxReplacements`는 파일 순서로 치환 수를 제한하고(`0`이면 전부, `sd -n`과 같음), `expectedReplacements`가 맞지 않으면 아무것도 쓰지 않음
    - 모든 항목을 쓰기 전에 메모리에서 먼저 계획하므로 항목 하나가 실패하면 아무것도 쓰지 않으며, 같은 파일 항목은 순서대로 적용
    - 512 KiB 이상 파일은 전체 Myers diff 대신 치환 편집 스팬으로 항목별 unified diff 미리보기를 만들고, 스팬이 250,000건을 초과하거나 지원하지 않는 형상이면 전체 diff로 폴백
    - 어느 항목이든 `dryRun: true`면 호출 전체를 미리보기로 처리하고, 실제 적용한 편집도 항목별 unified diff를 반환
    - UTF-8(BOM 유지), UTF-16 LE/BE BOM, EUC-KR/CP949 파일은 원래 인코딩으로 다시 씀
    - `sd`와 다른 점:
        1) `wordMatch`는 `rg -w`의 단어 규칙을 따름: `foo|bar`는 전체가 단어 경계를 유지하고, `--flag`처럼 기호로 시작하거나 끝나는 패턴도 일치;
        2) CRLF 파일에서도 `^`, `$`가 동작;
        3) look-around와 backreference가 오류 없이 동작;
        4) 없는 group 참조는 빈 문자열을 넣지 않고 오류;
        5) 치환 문자열의 `\n` 같은 backslash escape는 해석하지 않고 그대로 유지.
7. **compare-two-files**
    - `path`를 `otherPath`, 또는 inline `content`나 `content_path`와 비교해 git 없이 git 형식 unified diff를 반환
    - 옵션: `contextLines`(3), `ignoreWhitespace`(`git diff -b`), `algorithm` `myers`(기본), `patience`, `histogram`
    - CRLF와 LF는 비교 전에 맞추고 `eolChanged`로 보고하며, NUL 바이트가 든 글은 UTF-16이 아니면 거부하고 한쪽당 64 MiB로 제한
    - 양쪽 모두 UTF-8, UTF-16, EUC-KR 디코딩
    - 긴 diff는 출력 예산 근처에서 잘리고 `truncated: true`가 붙지만 추가·삭제 줄 수는 정확히 유지
8. **ast-grep 탐색**
    - 서버는 `replace-pattern-in-files` `mode: "ast"`에 쓸 `ast-grep` CLI를 다음 순서로 찾음:
        1) `RUST_FS_MCP_AST_GREP`, 절대 경로 또는 서버 작업 디렉터리 기준 상대 경로이며, `.cmd`, `.bat`, `.ps1` wrapper는 npm native 실행 파일로 해석하거나 오류;
        2) Windows에서는 서버 실행 파일 폴더, System32, Windows 폴더(Rust 표준 `Command` 순서);
        3) `PATH`의 절대 경로 항목, 빈 항목과 상대 경로 항목은 건너뜀;
        4) `ast-grep.cmd` shim 옆에 있는 npm `@ast-grep/cli` 설치의 native 실행 파일.
    - 모든 외부 도구는 Windows에서는 Job Object 안에서, Unix에서는 자체 process group으로 실행되므로, 시간 초과, 호출 취소, 서버 종료 시 하위 프로세스까지 종료됨
    - Claude Code의 숨은 conhost처럼 서버에 console이 있으면 자식이 그것을 물려받고, console이 없으면 `CREATE_NO_WINDOW`를 유지해 약 7 ms 더 걸림

### 4. 검색

1. **search-file-contents**
    - ripgrep 호환 정규식 내용 검색을 프로세스 안에서 실행하고 batch 결과를 바로 반환
2. **플래그**
    - `ignoreCase`, `literal`(`rg -F`), `wordMatch`(`rg -w`), `multiline`(`rg -U`), `contextLines`, `beforeLines`, `afterLines`, `includeHidden`, `filePattern`, `excludePatterns`, `maxResults`, `maxColumns`, `respectGitignore`, `noDefaultExcludes`, `encoding`, `timeout_ms`
    - `filePattern`은 `*.rs|*.toml`처럼 `|`로 이은 glob을 받음
    - `excludePatterns`는 뺄 파일의 glob 배열이며 `filePattern`보다 우선함
3. **기본값**
    - `ignoreCase`를 생략하면 smart-case
    - 저장소 `.gitignore`를 따르며, `respectGitignore: false`면 무시 대상 파일도 검색
    - `node_modules/`, `target/`과 `includeHidden: true`일 때의 `.git/`은 건너뛰며, `noDefaultExcludes: true`이거나 검색 루트가 그 안이면 검색
    - `contextLines`는 2, `timeout_ms`는 25000
    - `beforeLines`, `afterLines`는 `rg -B`, `rg -A`처럼 한쪽만 정하며, 하나만 주면 `contextLines`를 함께 주지 않는 한 반대쪽은 0
    - `maxColumns`(500)보다 긴 줄은 일치 위치 주변만 남김. `0`이면 줄을 자르지 않지만, 출력 예산의 절반보다 긴 줄은 그래도 자름
4. **결과**
    - 경로순으로 정렬하며, 한도에 걸리면 그 순서로 앞선 매치를 남김
    - `maxResults`(1 이상)는 매치만 세고, 매치마다 문맥 줄은 그대로 붙음
    - 응답 예산에 닿으면 수집을 멈추고 `limitReached: true` 표시
    - 시간 초과 시 그때까지 찾은 결과를 `timedOut: true`와 함께 반환
    - 없는 검색 경로는 0건이 아니라 오류이며, 오류에 가장 가까운 기존 폴더와 비슷한 이름을 적음
    - `totalCount`는 매치 줄만 세고 파일 헤딩과 문맥 줄은 제외하며, 결과가 잘려도 전체 수를 세며, 다 세지 못한 하한값이면 `totalAtLeast: true` 표시
    - batch 항목들은 출력 예산을 나눠 씀: 작은 항목은 온전히 두고 큰 항목을 자르며, 이때 안내 줄이 전체 매치 중 몇 줄을 보여 줬는지 알림
    - 검색하지 않은 대상이 있으면 매치 위에 대괄호 한 줄로 그 대상과 포함하는 옵션을 알려 줌. 예: `[0 matches here, but 2 in node_modules (noDefaultExcludes: true)]`. 매치가 있으면 숨김·gitignore 대상은 알리지 않음
5. **정규식 문법**
    - Rust regex: 선형 시간 엔진이며 `\d \w \b`가 Unicode 기준이라 한글 단어 경계도 동작
    - look-around와 backreference는 fancy-regex로 자동 전환되며, backtrack 한도로 제한하고 `timeout_ms` + 1초에 멈추는 kill 가능한 worker 프로세스에서 실행, kill이나 worker crash는 그 항목만 실패시키고 서버는 계속 동작
    - fancy-regex 문법 오류를 포함한 잘못된 정규식은 한 번만 리터럴 검색으로 fallback하며, backend label이 입력 패턴 기준 위치와 함께 오류를 알려 줌
    - 지원하지 않는 Unicode 모드 전환, 재귀 깊이, 컴파일 크기 같은 엔진 한도는 그대로 오류
    - `wordMatch`는 감싸기 전에 패턴만 따로 검증하므로 짝이 맞지 않는 `)`는 문법 오류이고 `(?x)` 주석은 동작
6. **기타 동작**
    - 바이너리 파일은 건너뛰고 이름을 알려 줌. BOM 없는 UTF-16은 검색하며, 전원 차단으로 손상된 로그처럼 NUL 바이트가 섞인 텍스트도 이어진 NUL 바이트를 공백 하나로 읽어 검색함
    - 큰 패턴은 `pattern_path`로 전달 가능
    - `^`와 `$`는 CRLF 파일에서도 LF 파일처럼 줄 경계에 일치하므로 `off$`, `^$`, `^\s*$`가 두 형식에서 같은 줄을 반환
    - 줄 단위 검색은 패턴이 CR을 직접 지정할 때만 줄 끝의 CR을 포함하므로, `\r`과 `\r$`는 파일의 CRLF 줄을 찾음
    - `\n`이 꼭 필요한 패턴은 줄 단위로는 일치할 수 없어 `multiline: true` 없이는 오류이고, 있어도 없어도 되는 `\n`은 검색하면서 안내 한 줄을 붙임
    - `\n`만 쓴 multiline 패턴이 CRLF 파일에서 아무것도 찾지 못하면 `write \r?\n for \n` 안내를 붙임
    - `multiline: true`에서는 `$`가 `\r`과 `\n` 사이에 일치하지 않으므로 `\r$` 대신 `\r\n`으로 써야 하며, 이 때문에 아무것도 찾지 못하면 안내를 붙임
7. **find-paths-by-attributes**
    - `fd` 방식으로 이름 정규식 또는 glob으로 파일과 디렉터리를 찾으며, 내용은 읽지 않고 `search-file-contents`와 같은 `ignore` 탐색을 씀
    - `pattern`은 smart-case 정규식, `glob`은 `|`로 대안을 잇는 glob이며, `pattern`에 glob을 넣으면 정규식으로 유효하지 않거나 정규식으로 일치하는 항목이 없을 때 glob으로 읽고 그 사실을 알려 줌
    - 둘 다 깊이와 무관하게 디렉터리를 포함한 항목 이름과 비교하되, `/`가 든 `glob`은 root 기준 경로와 비교하고 거기서 못 찾으면 임의 깊이로 다시 찾음. `/` 없이는 일치할 수 없는 정규식 `pattern`은 `fullPath: true`처럼 root 기준 경로와 비교함
    - 절대 경로 `glob`은 검색 root 아래면 동작하고, root 밖을 가리키면 오류
    - `fullPath: true`면 둘 다 root 기준 `/` 경로와 비교하며, 이때 `*`는 `/`에서 멈추므로 깊이와 무관하게 찾으려면 `**/*.rs` 사용
    - 숨김 항목은 `includeHidden: true`이거나 pattern 또는 glob이 `.`으로 시작할 때만 포함
    - 저장소 `.gitignore`는 `search-file-contents`처럼 따르며, `node_modules/`, `target/`, `.git/`은 `noDefaultExcludes: true`가 아니고 root도 그 안이 아니면 건너뜀
8. **find-paths-by-attributes 필터**
    - `type`(`any`, `file`, `directory`, `symlink`), `extension`(`rs|toml`), `empty`, `minDepth`/`maxDepth`, `excludePatterns`(`fd --exclude`), `followLinks`
    - `size`는 `fd -S`를 따름: `+10k` 이상, `-1M` 이하, `500b` 정확히, `+1k,-1M` 범위. 단위는 0을 빼고 `b`부터 `t`까지 필수이며 `k`는 1000, `ki`는 1024이고, 파일에만 적용
    - `changedWithin`, `changedBefore`는 기간(`30m`, `2h`, `7d`, `2w`) 또는 날짜(`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, RFC 3339, `@epoch`)를 받음
    - offset 없는 날짜는 `fd`처럼 로컬 시간 기준이며, DST로 겹치는 시각은 나중 시점, 건너뛴 시각은 전환 전 offset을 씀
    - `TZ`는 TZif 경로, IANA 이름, POSIX 규칙을 받고, `TZ`가 없으면 시스템 시간대를 쓰며, Windows의 IANA 이름은 ICU(Windows 10 1703 이상)가 필요하고 없으면 날짜가 오류
9. **find-paths-by-attributes 출력**
    - 첫 줄은 `<root>:`, 이어서 `/` 구분자의 root 기준 항목이 나오고 디렉터리는 `/`로 끝남
    - `details: true`면 `14 B` 같은 파일 크기와 UTC RFC 3339 수정 시각을 각각 탭 뒤에 덧붙이며, 디렉터리에는 시각만 붙음
    - `lines: true`면 탭과 파일별 줄 수를 `3 lines`처럼(바이너리는 `binary`) 덧붙이며 `find | xargs wc -l`을 대신함
    - `sortBy`는 `path`(기본, 경로 구성 요소 단위), `modified`(최신순), `size`(큰 순), `lines`(줄 많은 순, `lines` 포함)이며, `maxResults`는 그 순서의 정확한 앞부분을 반환
    - 부분 결과는 `limitReached: true` 또는 `timedOut: true`로 표시하며, 첫 항목을 찾기 전에 시간이 초과되면 오류
    - 일치하는 항목이 없으면 건너뛴 항목을 최대 500 ms 동안 다시 확인해, `nothing matched as asked, but includeHidden: true finds .env`처럼 찾을 수 있는 옵션을 알려 주고, 시간이 다 되면 전부 확인하지는 못했다고 알려 줌

### 5. Git

1. **실행 방식**
    - 모든 git 도구는 `path`가 필수이며, 그 worktree 안에서 git CLI를 실행
    - `paths`, `filesToStage`, `filePath`는 `path`를 기준으로 읽으며(`path`가 파일이면 그 폴더 기준), 저장소 루트에서만 존재하는 이름은 두 해석을 함께 보여 주며 거부하고 아무것도 바꾸지 않음
    - toplevel은 호출마다 조상의 `.git` 마커(표준 gitdir 또는 `gitdir:` 파일)를 훑어 `git rev-parse` 스폰 없이 찾으며, `GIT_DIR`·`GIT_WORK_TREE` 같은 탐색 환경 변수, bare 저장소, UNC 경로, 저장소 설정의 `extensions.*`, 다른 사용자가 소유한 저장소, 애매한 형상은 `git rev-parse`에 맡김
    - `core.worktree`나 `GIT_WORK_TREE`가 다른 곳을 가리키는 저장소는 읽기만 가능: `show-git-status`, `show-git-diff`, `show-git-revision`은 읽으면서 그 폴더를 `workTree`로 알려 주고, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`은 거부
    - `git`은 PATH의 절대 경로 항목에서만 찾음
    - git 자식 프로세스는 `GIT_TERMINAL_PROMPT=0`으로 실행되므로 console에서 자격 증명을 묻지 않음
    - git 명령은 커밋 hook을 포함해 120초가 지나면 멈추며, 이 한도를 바꾸는 옵션은 없음
    - 한 서버에서 같은 작업 트리를 바꾸는 호출(`stage-git-changes`, `commit-git-staged`, `amend-git-commit`)은 차례로 실행되므로 병렬 호출이 서로의 `index.lock` 때문에 실패하지 않으며, 30초를 기다린 호출은 아무것도 바꾸지 않고 오류로 끝남
    - Windows에서 git 자식은 서버에 console이 붙어 있으면 그것을 물려받고, 없으면 `CREATE_NO_WINDOW`로 실행됨
    - 없는 경로는 `Path does not exist`와 함께 가장 가까운 기존 폴더와 비슷한 이름을, git이 저장소로 인식하지 못한 경로는 `Not a git repository`를, 그 밖의 실패는 `Cannot open the git repository at <path>`와 git 원문 메시지를 보고
2. **show-git-status**
    - `status --porcelain --branch`를 실행하며, `includeUntracked: false`면 추적하지 않는 파일을 숨김
3. **stage-git-changes**
    - 경로를 stage하며 `all`/`update`/`force` 지원, `paths`가 없으면 `path` 아래 전부를 stage하고, `paths: []`는 거부
    - 무시 대상 파일에는 `force: true`가 필요하며, 오류 메시지가 이를 알려 줌
    - 응답은 `Files staged: N`으로 시작하고, 일부만 stage한 뒤 난 오류는 `Files staged before this error: N`으로 개수를 알려 줌
4. **commit-git-staged**
    - git 설정의 identity를 쓰고, 빠진 `user.name`이나 `user.email`만 `rust-fs-mcp`로 채워 로컬 git 설정 없이도 커밋됨
    - `author`(`name`과 `email`)는 author와 committer를 함께 덮어씀
    - `filesToStage`는 추적하지 않던 파일을 포함해 그 파일들의 작업 트리 내용만 커밋하며, 이미 stage한 항목은 staged 상태로 남고, 거부되거나 실패한 커밋은 index를 원래대로 둠
    - `filesToStage: ["."]`는 새 파일을 포함해 `path` 아래의 모든 변경을 커밋
    - `amend`, `allowEmpty`, `noVerify`를 지원하고, 메시지는 `message` 또는 `messagePath` 파일에서 읽으며, 파일의 UTF-8 BOM은 뺌. 메시지 길이에는 제한이 없으며, 명령행에 담기에 너무 긴 메시지는 임시 파일로 git에 넘김
    - 메시지는 Conventional Commit 헤더로 시작해야 함: 소문자 영어로 시작하는 type, 선택 scope, 선택 `!`, 요약이며, scope와 요약은 언어 무관
    - 커밋이 만들어진 뒤 git이 중단되어도 `The commit exists, but git did not finish after it`로 커밋 사실을 알려 주므로, 다시 커밋하기 전에 확인
5. **amend-git-commit**
    - 마지막 커밋을 다시 씀: 메시지가 없으면 `--no-edit`, 있으면 검증한 새 메시지 사용
    - `author` 또는 `resetAuthor`(함께 쓸 수 없음), `commit-git-staged`와 같은 `filesToStage`, `allowEmpty`, `noVerify` 지원
    - amend는 `commit-git-staged`의 `amend`를 포함해 author 날짜도 현재 시각으로 갱신
6. **show-git-diff**
    - `staged`, `nameOnly`, `stat`, `source`/`target`, `contextLines`, `check`, `paths` 필터로 `git diff`를 실행하며, `paths`가 없으면 저장소 전체를 비교
    - `check`, `nameOnly`, `stat`, `contextLines` 순으로 앞의 것이 우선
    - `staged`는 index를 `HEAD`, 또는 `source`나 `target`으로 준 revision 하나와 비교하며, `staged`에 revision 두 개나 범위를 주면 오류
    - 출력은 항상 git의 기본 diff이며, git의 색상, 외부 diff, textconv 설정은 영향을 주지 않음. `show-git-revision`도 같음
    - 파일 내용은 파일별로 UTF-8 또는 EUC-KR/CP949로 디코딩하므로 diff 하나에 두 인코딩이 함께 있어도 됨
    - EUC-KR 파일의 diff는 UTF-8 텍스트로 돌아오므로 `git apply` 전에 EUC-KR로 바꿔야 함
7. **show-git-revision**
    - `object`와 `objects[]` 중 하나를 `git show`로 출력하고 둘 다 없으면 `HEAD`를 출력하며, `filePath`를 주면 각 시점의 그 파일 내용을 보여 줌
    - object 이름에는 `HEAD:docs/my file.md`, `:/fix login`, `HEAD@{2 days ago}`처럼 공백이 들어가도 됨
    - `stat: true`는 patch 대신 파일 요약을, `format: "raw"`는 원본 커밋 헤더를 출력
    - 파일 내용은 `show-git-diff`와 같은 방식으로 디코딩
8. **옵션 주입 차단**
    - `-`로 시작하는 revision 입력은 거부하므로 revision으로 git 옵션을 끼워 넣을 수 없음

### 6. 웹

1. **search-web**
    - query 하나, `queries[]`, `items[]`(병렬)를 검색해 번호 붙은 제목, URL, snippet을 돌려줌; `maxResults` 기본 10, 최대 20
    - `engine`은 `auto`(기본), `google`, `duckduckgo`, `yandex`, `seznam`이며, 어느 것도 계정이나 키가 필요 없음
    - `auto`는 Google, DuckDuckGo, Yandex, Seznam 순으로 묻고 결과가 처음 나온 엔진에서 멈춤. Seznam은 한국어 페이지를 찾지 못하므로 한글 query면 건너뜀
    - 1순위인 Google Programmable Search는 `cse.google.com` element endpoint를 쓰므로 Google 도메인만 열린 망에서도 동작함. DuckDuckGo는 HTML 페이지(form POST), Yandex와 Seznam은 공개 결과 페이지를 읽음
    - 헤더 줄에 답한 엔진과 앞선 엔진이 답하지 못한 이유를 적고, structured `fallbackFrom`에도 같은 이유를 담음
    - Google은 공개 웹 전체 검색 엔진 id와 캐시한 `cse_token`(10분)을 쓰고, Google이 거부하면 1회 새로 받음. 여기 엔진은 모두 바뀔 수 있는 비공식 경로라 나머지 엔진이 뒤를 받침
    - `fetchTop: N`(최대 5)은 상위 N개 결과의 readability 본문을 `fetchChars`(기본 3000)씩, 페이지당 10초와 5,000,000 byte 안에서 병렬로 함께 돌려줌. 이 읽기는 fallback 단계를 쓰지 않으며, 막힌 페이지는 한 줄 `(fetch failed: ...)` 메모로 대신함. 상위 결과의 PDF도 `pdftotext`가 있으면 텍스트를 돌려줌
    - `lang`은 Google의 인터페이스 언어이고, `ko`면 DuckDuckGo의 한국 지역도 고름. 한글 query면 기본 `ko`, 아니면 `en`. Yandex와 Seznam은 쓰지 않음
    - query 하나의 엔진 요청들은 `timeoutMs`(기본 15000) 예산 하나를 나눠 쓰고, `auto`에서는 남은 시간을 아직 물을 엔진 수로 똑같이 나눔. `fetchTop` 페이지 읽기는 그 뒤에 자체 제한으로 실행됨
    - 요청을 거부한 엔진(챌린지, CAPTCHA, HTTP 403, 429, 503)은 `auto`가 5분 동안 건너뛰고, 연결할 수 없거나 호스트 이름을 찾지 못한 엔진은 1분 동안 맨 뒤에 물음. 시간 안에 물은 Google 엔진 id가 모두 그 밖의 방식(다른 상태, 오류 본문, 토큰 없음, 읽을 수 없는 응답)으로 실패해도 `auto`는 Google을 5분 동안 건너뛰며, 빈 결과와 모든 id가 HTTP 400으로 거절한 query는 실패로 치지 않음. 엔진 이름을 지정하면 그대로 시도하며, 답이 오면 건너뛰기를 끝냄
    - 연결을 버린다고 기억된 엔진은 5분 동안 바로 실패하므로(아래 전송 항목) `auto`는 곧장 다음 엔진에 물음. `auto`에서 엔진 하나가 실패하면 서버는 다음 엔진에 묻는 동시에 그 뒤 엔진들의 연결을 확인하고, 거기서 답이 없던 엔진에는 다시 연결하지 않음. 따라서 연결을 버리는 뒤 엔진들은 모두 합쳐 연결 확인 한 번, 기본 `timeoutMs`에서 이름 조회를 빼고 약 3초만 쓰며, 첫 엔진이 연결을 버리면 그 앞에 자체 확인 시간이 더 듦
2. **fetch-page-text**
    - URL 하나 또는 여러 개를 HTTP/HTTPS로 가져오며, 브라우저는 아래 fallback 단계에서만, `[web]`에 `browser = true`가 있을 때만 시작함
    - 읽을 수 있는 페이지나 PDF만 성공으로 처리: 2xx가 아닌 상태, 그 밖의 바이너리, 빈 페이지, script나 새로고침 지시만 있는 페이지는 `save it with download-url-to-file, then open it with read-whole-files` 같은 다음 방법을 알려 주는 오류
    - PDF는 모든 `dump` 모드에서 `pdftotext`로 읽은 쪽별 텍스트(`--- page N ---` 줄)를 돌려주며, `offset`과 `maxChars`는 페이지와 같음. `pdftotext`가 없거나 PDF에 텍스트가 없으면 `download-url-to-file`과 사유를 알려 주는 오류. 추출하는 중에 제한 시간이 끝나면 텍스트 추출 시간이 모자랐다고 알려 주는 오류
    - 요청한 주소에서 로그인 페이지로 가는 redirect는 그대로 성공이 되지 않음: fallback 단계를 시작하고, 그 단계가 찾지 못하거나 꺼져 있으면 오류. `fetchTop`, `download-url-to-file`, `isUrl`을 쓴 `read-whole-files`는 오류로 보고함
    - 스크립트가 채우는데 완성하지 못한 거의 빈 페이지와, 거부당한 뒤에 찾은 거의 빈 페이지에는 다음 방법을 적은 `[note: ...]` 줄이 붙고, structured `note` 필드에도 같은 글을 담음
    - `dump`로 출력 모드를 고름: `markdown`(기본), `text`, `links`, `readability`(본문), 원본 `html`
    - 긴 렌더링 결과는 `offset`/`maxChars`로 나눠 읽으며, 0보다 큰 `offset`은 최근 5분 안에 렌더링한 텍스트를 이어 읽고 `offset` 0은 다시 가져옴
    - 상대 링크와 redirect 대상은 RFC 3986에 따라 해석: query만 있는 참조, fragment만 있는 참조, dot segment, `//host` 형태를 처리하고, 자체 scheme을 가진 참조는 대소문자와 관계없이, `mailto:` 같은 비HTTP scheme까지 원문 그대로 유지
    - `markdown` 출력의 링크와 이미지, `links` 출력의 주소는 절대 주소
    - 페이지가 나중에 `<template for="id">`로 보내는 내용은 그 `id`를 가진 요소의 자리에 나오며, 그 안의 template에 둔 긴 글도 보여 줌
    - Latin-1로 잘못 선언했지만 올바른 UTF-8인 페이지는 UTF-8로 읽음
    - 봇 챌린지(Cloudflare, Vercel, AWS WAF, DataDome, Akamai, DuckDuckGo, CAPTCHA 페이지, 일반 JavaScript/cookie 검사)는 콘텐츠로 돌려주지 않고 에러에 이름을 밝히며, HTTP 200으로 온 챌린지 페이지도 같음
3. **fetch-page-text fallback**
    - `fallback`(기본 `true`)이면 봇 챌린지, 로그인 페이지로 가는 redirect, HTTP 403, 429, 503, 끝없는 redirect를 만났을 때 다음 단계를 차례로 밟음. 연결할 수 없는 호스트나 시간 초과에는 밟지 않음. 처음으로 읽을 수 있는 페이지를 쓰되, 보이는 글이 200자 미만인 페이지는 더 나은 결과가 없을 때만 씀:
        1) 두 번째 클라이언트 신원: 같은 URL을 Safari User-Agent로 다시 요청하고, 같은 호스트 안의 스크립트·쿠키 검사 이동을 4번까지 따라감. `browser = true`면 페이지 자체의 JavaScript 검사를 네트워크를 막은 설치 브라우저에서 계산함;
        2) 설치된 브라우저, 기본은 꺼짐: `[web]`에 `browser = true`가 있으면 빈 프로필로 창 없이 페이지를 엶;
        3) Wayback Machine: HTTP 200인 가장 최근 snapshot이며 내용이 오래되었을 수 있음. 브라우저가 꺼져 있거나 실패하면 즉시, 아니면 2단계가 시작된 지 6초 뒤에 물음.
    - Reddit처럼 JavaScript 검사로 답하는 사이트에는 `browser = true`가 필요하며, 설정 예시는 [설정](#4-설정)에 있음
    - 브라우저 단계는 Windows에서는 등록된 Chrome, Chromium, Brave, Vivaldi를 쓰고 Edge는 쓰지 않으며, 그 밖의 OS에서는 `PATH`의 `google-chrome`, `chromium`, `chromium-browser`, `brave-browser`를 씀
    - 브라우저는 동시에 최대 4개까지 실행함. 다운로드는 막고, loopback 필터가 페이지가 불러오는 모든 주소에 SSRF guard를 적용하며, 호출이 끝나거나 시간이 다 되거나 취소되면 브라우저를 멈추고 프로필을 지움
    - CAPTCHA가 나온 뒤, 남은 시간이 3초 미만일 때, `[web] proxy`가 설정된 동안에는 브라우저를 시작하지 않음. 브라우저는 proxy를 거치지 않기 때문
    - 어떤 단계도 CAPTCHA를 풀지 않으며, 쓰는 브라우저의 로그인이나 쿠키를 가져오지 않음
    - 스크립트로 그리는 페이지처럼 읽을 텍스트가 없는 2xx 페이지는 같은 호스트로 가는 스크립트 이동을 따라가거나, `browser = true`면 브라우저로 열어 완성함. `dump: "html"`은 원본을 그대로 돌려줌
    - fallback 결과는 헤더 줄과 structured `via`, `sourceUrl`, `originStatus`, `originBlockedBy` 필드에 출처를 밝히며, structured `status`는 원 응답이 아니라 돌려준 페이지의 상태임
    - 원 요청과 fallback 요청 전체가 `timeoutMs` 예산 하나를 나눠 씀
    - loopback으로 해석되는 호스트는 모든 fallback 단계를 건너뜀
    - fallback은 URL fragment를 뗌. 거부당한 URL에 userinfo나 토큰류 query 키(`token`, `signature`, `session`, `code`, `key`, `X-Amz-*` 등)가 있으면 archive.org로 보내지 않으며, 두 번째 신원과 브라우저는 그대로 그 사이트에 요청함. `?id=5` 같은 일반 query는 archive.org에도 보냄. 이 검사가 놓치는 비밀값은 [네트워크와 개인정보](#네트워크와-개인정보)에 적음
    - 서버는 성공한 단계를 호스트별로, 거부를 페이지별로 5분 동안 메모리에 기억함. 새로 가져올 때마다 페이지의 원래 주소에 먼저 묻는 것은 같고, 다시 거부당한 뒤의 단계만 달라짐:
        1) 그 호스트에서 마지막으로 성공한 단계가 먼저;
        2) 전에 모든 단계가 거부당한 페이지는 Wayback Machine이 다른 단계보다 먼저이고, 거기에도 사본이 없었으면 다른 단계에 다시 묻지 않고 실패;
        3) 한 호스트의 두 페이지가 거부되고, 그 사이에 읽을 수 있는 응답도 기억된 성공 단계도 없으면 그 호스트의 모든 페이지에서 Wayback Machine이 먼저.
    - 직접 받았든 단계를 거쳤든 읽을 수 있는 응답이 오면 그 호스트의 거부 기억이 지워지고, 오류에 적힌 `timeoutMs`를 주면 모든 단계를 다시 시도함
    - 모든 단계가 실패하면 에러의 `Fallback tried:` 아래에 단계별 사유를 싣고, `fallback: false`는 모든 단계를 끄고 원 응답 에러만 돌려줌
4. **convert-html-to-text**
    - 이미 가진 HTML(inline `html` 또는 로컬 파일 `path` 중 하나)을 네트워크 없이 `dump`의 markdown, text, links, readability로 변환하며, 상대 링크는 `baseUrl`이나 페이지의 절대 주소 `<base href>`로 절대 주소가 되고, 둘 다 없으면 원문 그대로 남음
    - 파일은 BOM, 선언된 charset, 자동 감지(UTF-16, EUC-KR/CP949) 순으로 디코딩하며, PDF 등 바이너리나 빈 입력은 오류
    - 256단계보다 깊게 중첩된 HTML은 그 깊이에서 평탄화하며, `fetch-page-text`도 같은 파서를 씀
5. **download-url-to-file**
    - URL 하나 또는 여러 개를 임시 파일로 스트리밍하고, 봇 챌린지나 로그인 페이지가 아닌 2xx 응답을 비어 있지 않은 본문까지 온전히 받았을 때만 제자리로 rename
    - `overwrite: true`는 기존 파일을 먼저 지우지 않고 그 rename으로 교체하므로, 어떤 실패든 원본이 그대로 남고 오류는 `nothing was written to <path>`로 끝남
    - 강제 종료된 서버는 `.download-*.tmp` 파일을 남길 수 있으며, 같은 폴더에 받는 다음 다운로드가 10분이 지난 그런 파일을 지움. 시스템 임시 폴더에 남은 `rust-fs-mcp-pdf-*.pdf` 파일은 다음 PDF 읽기가 같은 방식으로 지움
    - 한 batch에서 목적지가 같은 항목은 병렬이 아니라 순서대로 실행되며, `overwrite`가 없으면 뒤 항목이 `File already exists`로 실패
6. **전송과 identity**
    - 기본 전송은 Chrome의 TLS·HTTP/2 동작을 흉내 내는 `wreq`(Cargo 기능 `web-wreq`)임. `[web]`의 `transport = "ureq"`나 `--no-default-features` 빌드는 고정된 예전 Chrome 헤더 집합을 보내는 단순한 `ureq` 클라이언트를 씀. `[web]`의 모든 키는 [설정](#4-설정)에 있음
    - `wreq`는 `[web] profile`로 정한 Chrome 버전이 Windows에서 보내는 헤더를 `Sec-Ch-Ua*` client hint까지 보냄
    - Chrome 148·149나 Mac용 Safari 26의 `userAgent`를 지정하면 그 브라우저의 헤더와 TLS 동작을 씀. Edge와 Opera를 포함한 그 밖의 값은 프로파일 헤더에서 `Sec-Ch-Ua*` client hint 세 개를 빼고 보내며, 안에 줄바꿈이나 NUL이 든 값은 `Invalid User-Agent header value`로 실패함
    - `wreq`는 응답 cookie를 메모리에 남겨 다음 요청에 쓰고 `gzip`, `br`, `deflate`, `zstd`를 압축 해제하며, `ureq`는 cookie를 남기지 않고 `gzip`만 압축 해제함
    - 두 전송 모두 proxy 환경 변수를 읽지 않음
    - `timeoutMs` 데드라인 하나가 redirect 체인 전체와 identity 재시도를 함께 덮으며, SSRF 검사와 고정 DNS는 redirect hop마다 반복함
    - 직접 보내는 요청은 먼저 호스트에 TCP로 연결해 봄: IPv4와 IPv6를 섞어 주소를 최대 6개까지 0.15초 간격으로 각각 최대 2.5초(20000보다 큰 `timeoutMs`면 그 8분의 1, 최대 10초) 동안 시도하고, 가장 먼저 답한 주소로 요청을 보냄. 그 주소는 1분 동안 다시 확인하지 않고 쓰되, 그 주소로 보낸 요청이 응답 없이 끝나거나 1.9초 이상 걸리거나 로컬 네트워크 주소가 바뀌면 다시 확인함. 그 주소가 더는 연결을 받지 않으면 같은 요청이 호스트의 다른 주소를 시도함
    - 답하는 주소가 없으면 `timeoutMs`를 다 기다리지 않고 `connect timed out (host unreachable from this network)`로 끝나며, 메시지에 위의 연결 제한을 적음. 그 뒤 서버가 백그라운드에서 확인함: 다른 공개 호스트가 답하면 실패한 호스트의 모든 주소에 다시 연결해 보고, 두 번째도 모두 시간 초과일 때만 같은 호스트와 포트가 5분 동안 바로 실패함. 거부된 포트, TLS 오류, HTTP 오류는 기억하지 않음
    - 따라서 네트워크가 끊겼을 때나 이 서버 프로세스가 아직 다른 공개 호스트에 연결한 적이 없을 때의 실패는 기억하지 않음. DNS가 다른 주소를 주거나 로컬 네트워크 주소가 바뀌면 기억은 효력을 잃고, `fetch-page-text`, `search-web`(`fetchTop` 페이지 포함), `download-url-to-file`에 기본값보다 큰 `timeoutMs`를 주면 기억이 있어도 다시 연결함. `read-whole-files`의 `isUrl`은 `timeoutMs`를 받지 않으므로 그런 호스트는 `fetch-page-text`로 읽음. loopback 대상과 `[web] proxy`를 거치는 요청은 이 단계를 건너뜀
    - `maxBytes`는 도착하는 대로 압축 해제한 byte를 세며, 본문이 이를 넘는 순간 오류가 됨
    - `[web] proxy`는 `localhost`, `127.0.0.1`, `::1`로 가는 것을 뺀 `wreq` 요청을 proxy로 보냄. 잘못된 proxy URL이면 요청이 실패하며 오류에 자격 증명은 나오지 않음
    - `[web] identity_retry`(기본 `true`)면 `wreq`는 봇 챌린지가 없는 단순 HTTP 403을 받았을 때 같은 제한 시간 안에서 다른 Chrome 버전으로 한 번 더 요청함. 사용자 지정 `userAgent`, form POST 검색, `download-url-to-file`에는 이 재시도가 없으며, 재시도 자체가 실패하면 첫 응답을 씀
7. **SSRF guard**
    - URL은 RFC 3986 퍼센트 인코딩이어야 함: 공백과 제어 문자를 그대로 보내면 `Invalid URL`로 거부됨(공백은 `%20` 사용)
    - `search-web`, `fetch-page-text`, `download-url-to-file`, `isUrl`을 쓴 `read-whole-files`는 호스트를 resolve해서 공개 주소가 아니면 거부: private, link-local, unique-local, CGNAT, multicast/reserved, IPv4를 품은 IPv6 형태
    - redirect hop마다 다시 검사
    - 로컬 개발용으로 loopback(`localhost`, `127.0.0.0/8`, `::1`)은 허용하되, loopback으로 가는 redirect는 요청한 URL 자체가 loopback일 때만 따라감
    - 검증한 주소를 연결 resolver에 고정하므로, 검사와 연결 사이에 DNS 응답이 바뀌어도 요청 대상이 바뀌지 않음
    - `[web] proxy`를 설정하면 proxy가 대상을 resolve하므로 DNS 고정은 직접 연결에만 적용되고, private 대상은 로컬에서 여전히 거부함
8. **재시도**
    - `fetch-page-text`, `download-url-to-file`, `isUrl`을 쓴 `read-whole-files`는 멱등 GET 요청이므로, 응답 byte가 오기 전에 연결이 reset되면 1회 재시도하고, 두 번째 reset은 오류로 보고함
9. **본문 크기**
    - `fetch-page-text` 기본값 20,000,000 byte
    - `download-url-to-file` 기본값은 hard ceiling인 200,000,000 byte
    - 명시적 `maxBytes`로 두 값 모두 그 ceiling까지 조정 가능

### 7. 데이터베이스

1. **query-mysql-readonly**
    - config.toml의 `[mysql]` 절에 설정한 MySQL 서버에 호출당 읽기 전용 SQL 문장 하나를 실행
    - 그 절에 `host`와 `user`가 있을 때만 `tools/list`에 포함되며, 절 없이 호출하면 켜는 방법을 안내하는 오류를 반환
    - 허용 문장: `SELECT`, `SHOW`, `DESCRIBE`/`DESC`, `EXPLAIN`, `WITH ... SELECT`
    - 스키마를 먼저 읽고(`SHOW`, `DESCRIBE`, `TABLE_SCHEMA`와 `TABLE_NAME`으로 거른 `information_schema`) 모든 `SELECT`는 `LIMIT`으로 작게 유지
2. **읽기 전용 게이트**
    - 게이트는 문장이 서버에 닿기 전에 다음을 거부함:
        1) 한 호출에 문장 두 개 이상;
        2) 실행 주석(`/*! ... */`, `/*M! ... */`);
        3) 세션 변수나 시간 제한을 바꾸는 optimizer hint(`SET_VAR`, `MAX_EXECUTION_TIME`);
        4) `WITH` 뒤의 `INSERT`, `UPDATE`, `DELETE`, `REPLACE`;
        5) 잠금 읽기(`FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE`);
        6) 대기하거나, 잠금을 잡거나 풀거나, 파일에 닿는 함수: `SLEEP`, `BENCHMARK`, `GET_LOCK`, `RELEASE_LOCK`, `MASTER_GTID_WAIT`, `LOAD_FILE` 등이며, 이름을 backtick으로 감싸도 같음. `IS_FREE_LOCK`과 `IS_USED_LOCK`은 잠금 상태를 읽기만 하므로 허용;
        7) sequence 변경(`NEXTVAL`, `SETVAL`, `NEXT VALUE FOR`)과, group replication, version token, 방화벽, 감사 로그, keyring처럼 서버 상태를 바꾸는 플러그인 함수;
        8) 따옴표 밖의 제어 문자(탭과 줄바꿈은 제외);
        9) `EXPLAIN ANALYZE`;
        10) `INTO OUTFILE`, `INTO DUMPFILE`.
    - 따옴표 문자열과 backtick 식별자 안의 키워드는 세지 않으므로 `SELECT 'FOR UPDATE'`는 통과함
    - 게이트는 `sql_mode=ORACLE`인 MariaDB의 Oracle식 `seq.NEXTVAL`을 알아보지 못하며, 아래의 읽기 전용 트랜잭션이 이를 막음
3. **실행**
    - 모든 문장은 multi-statement를 협상하지 않는 연결에서 `START TRANSACTION READ ONLY` ... `ROLLBACK` 안에서 실행됨
    - 마감 시각 하나가 이전 query 대기, 연결, 문장 실행을 모두 포함
    - 세션에 그 마감보다 조금 짧은 서버 측 시간 제한을 둠: MySQL은 `MAX_EXECUTION_TIME`, MariaDB는 fallback으로 `max_statement_time`
    - 시간 초과나 취소 시 연결을 버리고 두 번째 연결로 `KILL QUERY`를 보냄
    - 호출은 서버 프로세스당 연결 하나에서 직렬로 실행되며, 유휴 연결은 60초 동안 재사용한 뒤 닫음
    - 시간 초과, 끊김, 잘린 결과가 있었던 연결은 재사용하지 않고 닫음
4. **인자**
    - `sql`: 실행할 문장, `sql_path`는 UTF-8 파일에서 문장을 읽음
    - `maxRows`: 이번 호출의 행 상한, `mysql.max_rows`를 넘지 못함
    - `timeout_ms`: 이번 호출의 시간 제한, `mysql.query_timeout_ms`를 넘지 못함
5. **결과**
    - 행은 한 줄에 객체 하나씩 담은 JSON 배열로 반환되고 key는 `SELECT` 순서를 따르며, 중복 열 이름에는 `_2`, `_3` 접미사가 붙음
    - 정수와 실수는 JSON number, `DECIMAL`과 날짜·시간 값은 자릿수를 잃지 않도록 문자열로 유지
    - JSON 열은 JSON 그대로 넣고, `NULL`은 `null`, 출력 가능한 UTF-8이 아닌 binary 값은 `0x` hex로 바꿔 256 byte까지 표시
    - `maxRows`, 셀 값 기준으로 출력 예산의 절반, 열 이름까지 센 출력 예산 중 하나에서 잘린 결과는 온전한 행 뒤에서 끝나고 `truncated: true`를 보고하며, 메타데이터에는 `rowCount`(보여 준 행 수), `columnCount`, `queryMs`도 담김
    - 출력 예산보다 큰 행 하나는 행 안에서 잘리고 이때도 `truncated: true`를 보고하므로, 열을 줄이거나 `SUBSTRING`을 씀
6. **Wire 클라이언트**
    - 드라이버 crate 없이 내장한 클라이언트이며, TLS 없는 평문 TCP와 text protocol(`COM_QUERY`)을 씀
    - 인증은 `mysql_native_password`와 `caching_sha2_password`(fast path, RSA full authentication)를 지원
7. **보안 한계**
    - 연결에 TLS가 없어 문장과 행이 암호화 없이 네트워크를 지나므로 신뢰할 수 있는 네트워크에서만 사용
    - 게이트는 경계가 아니라 다중 방어의 한 겹이므로, 도구에는 그 자체로 읽기 전용인 데이터베이스 계정을 줌

### 8. SQLite

1. **run-sqlite-sql**
    - 로컬 SQLite 데이터베이스 파일 또는 `:memory:`에 SQL을 실행하며, 항상 노출되고 config.toml 절이 필요 없음
    - 어떤 문장이든 실행 가능: `SELECT`, `INSERT`, `UPDATE`, `DELETE`, DDL, `PRAGMA`, `ATTACH`, `VACUUM`, 그리고 순서대로 실행하다 첫 오류에서 멈추는 multi-statement 스크립트
    - 확장 로딩과 `sqlite3` 셸 dot-command(`.tables`, `.schema`, `.dump`)는 쓸 수 없으며, 스키마는 `sqlite_schema`와 `PRAGMA`로 읽음
    - 서버 프로세스 전체를 바꾸는 `PRAGMA`(`hard_heap_limit`, `soft_heap_limit`, `temp_store_directory`, `data_store_directory`)에는 값을 줄 수 없음
    - `foreign_keys`는 ON
2. **엔진**
    - 빌드할 때 C로 컴파일하는 번들 SQLite를 쓰는 rusqlite 0.44.0(모듈 `src/tools/sqlite/`)
    - `.cargo/config.toml`이 Windows gnullvm 타깃용 C 컴파일러와 archiver, `LIBSQLITE3_FLAGS = "SQLITE_ENABLE_MATH_FUNCTIONS"`를 설정
    - `sqrt()` 같은 수학 함수는 릴리스 아카이브처럼 그 변수를 설정하고 빌드했을 때만 있으며, `cargo install`에는 환경 변수로 줘야 함
3. **인자**
    - `path`: 필수, 데이터베이스 파일 경로 또는 `:memory:`이며, `file:` URI는 거부하고 디렉터리는 오류
    - `sql`: 실행할 스크립트, `sql_path`는 UTF-8 파일에서 읽음
    - `params`: `?`, `?NNN` placeholder에 위치 순서로 넣는 값, `namedParams`: `:name`, `@name`, `$name`에 넣는 값(접두사 유무 무관), 값은 null, boolean(1 또는 0), 정수, 실수, 문자열이며 둘을 함께 주면 오류
    - `readOnly`(기본 `false`): 파일을 읽기 전용으로 열어 SQLite가 모든 쓰기를 거부하며, `VACUUM`(`VACUUM INTO` 포함)도 거부하고 TEMP 테이블과 조회형 `PRAGMA`는 동작함
    - `create`(기본 `false`): 없는 파일은 `create: true`가 아니면 오류이고 부모 디렉터리는 미리 있어야 하며, `create`와 `readOnly`를 함께 주면 오류
    - `transaction`(기본 `false`): 스크립트를 `BEGIN IMMEDIATE`(`readOnly`면 `BEGIN`)와 `COMMIT`으로 감싸며, 오류가 나면 전체를 롤백
    - `maxRows`: 모든 문장에 걸친 행 상한, 기본 1000, 최대 10000
    - `timeout_ms`: 파일을 열 때부터 `COMMIT`까지 잠금 대기를 포함한 호출 전체의 시간 제한, 기본 30000, 최대 600000이며, 넘기거나 취소되면 실행 중인 문장이나 잠금 대기를 끝내고, `PRAGMA busy_timeout`은 잠금 대기를 줄이기만 함
4. **트랜잭션**
    - 호출마다 자기 연결을 열고 닫으므로 `BEGIN`과 `COMMIT`은 한 호출 안에 있어야 하며, 열린 채 남은 트랜잭션은 롤백되고 호출은 오류를 반환
    - `transaction: true`가 없으면 실패한 문장 앞의 문장들은 커밋된 채 남음
5. **결과**
    - 행은 한 줄에 객체 하나씩 담은 JSON 배열로 반환되고 key는 열 순서를 따르며, 중복 열 이름에는 `_2`, `_3` 접미사가 붙음
    - `INTEGER`와 `REAL`은 JSON number, `TEXT`는 문자열이며, `BLOB`이나 UTF-8이 아닌 `TEXT`는 `0x` hex로 바꿔 256 byte까지 표시
    - multi-statement 호출은 행을 반환한 문장마다 배열 위에 `-- statement N`을 붙이고 `OK (N statement(s), M row(s) affected)`로 끝나며, 행이 없는 단일 문장은 `OK (M row(s) affected)`를 보고
    - 구문 오류나 이름 오류는 스크립트 전체가 아니라 오류가 난 줄, 열, 그 주변 텍스트를 보여 줌
    - `RETURNING`이 있는 쓰기는 행이 잘려도 끝까지 실행됨
    - `maxRows`나 출력 예산의 절반에서, 또는 출력 예산에 걸려 행 하나의 안에서 잘린 결과는 `truncated: true`를 보고하며, 메타데이터에는 `statementCount`, `rowCount`, `columnCount`, `changes`, `lastInsertRowid`, `readOnly`, `queryMs`도 담김
    - 출력 예산보다 큰 행 하나는 행 안에서 잘리므로, 열을 줄이거나 `substr`을 씀
6. **안전**
    - 문장 게이트가 없어 쓰기, 삭제, DDL이 바로 적용되며, 읽기 전용 스위치는 `readOnly: true` 하나뿐
    - 데이터베이스가 바쁘거나 잠겨 있으면 재시도, `timeout_ms` 상향, `readOnly: true` 사용을 안내하는 오류를 반환하며, 이미 `readOnly: true`인 호출에는 앞의 둘만 안내

### 9. Redis

1. **run-redis-command**
    - config.toml의 `[redis]` 또는 `[redis.<name>]` 절에 설정한 대상에 Redis 명령을 실행하며, `tools/list`에는 `host`를 가진 대상이 하나라도 있을 때만 포함되고 대상 없이 호출하면 켜는 방법을 안내하는 오류를 반환
    - 설정한 주소에만 닿음: 호출은 대상 이름만 지정하고 host나 port는 지정할 수 없으며, 모르는 대상은 설정된 이름을 알려 주는 오류
    - 읽기, 쓰기, 삭제, `MULTI ... EXEC`, 관리용 읽기를 한 연결에서 순서대로 실행하며, 명령은 `[["HGETALL","user:1"],["DEL","tmp:1"]]` 같은 argv 배열
    - 대상 키와 기본값은 설정 절에 있음
2. **인자**
    - `target`: 대상 이름(`[redis]`는 `default`, `[redis.<name>]`은 `<name>`), 대상이 정확히 하나면 생략 가능
    - `commands`: 문자열로 된 argv 배열 1-100개, 순서대로 실행하며 숫자는 `"60"`처럼 문자열로 씀
    - `db`: 이번 호출의 논리 데이터베이스, 기본값은 대상의 `db`
    - `scanAll`: 커서가 0으로 돌아오거나 `maxItems`에 닿을 때까지 `SCAN`, `SSCAN`, `HSCAN`, `ZSCAN`을 반복
    - `maxItems`: 응답마다의 항목 상한, 대상의 `max_items`를 넘지 못하며 `scanAll`에는 2 이상이 필요함
    - `timeout_ms`: 호출 전체의 시간 제한, 대상의 `command_timeout_ms`를 넘지 못함
3. **게이트**
    - 호출의 모든 명령을 아무것도 보내기 전에 검사하며, 하나라도 걸리면 호출 전체를 거부함:
        1) 서버가 다른 주소에 닿게 하거나 서버 자체를 바꾸거나 멈추게 하는 명령: `MIGRATE`, `REPLICAOF`, `SLAVEOF`, `FAILOVER`, `SYNC`, `PSYNC`, `REPLCONF`, `SHUTDOWN`, `DEBUG`, `SAVE`, `SWAPDB`, `CLIENT PAUSE`/`UNPAUSE`, `GET`/`HELP`/`RESETSTAT`을 뺀 `CONFIG`, `LIST`/`HELP`를 뺀 `MODULE`, `LIST`, `GETUSER`, `RESET` 없는 `LOG` 같은 읽기를 뺀 `ACL`, 읽기가 아닌 `CLUSTER`·`SENTINEL` 하위 명령;
        2) 스트리밍: `SUBSCRIBE`와 그 변형, `MONITOR`(`PUBLISH`, `PUBSUB`은 동작);
        3) 연결 상태: `SELECT`(대신 `db` 사용), `AUTH`, `HELLO`, `RESET`, `QUIT`, `CLIENT REPLY`, `CLIENT TRACKING`;
        4) Lua 스크립팅: `EVAL`, `EVALSHA`, `EVAL_RO`, `EVALSHA_RO`, `FCALL`, `FCALL_RO`, `FUNCTION LOAD`, `FUNCTION RESTORE`;
        5) 1 ms부터 `timeout_ms`에서 500 ms를 뺀 값 밖의 차단 대기(`BLPOP`, `XREAD BLOCK`, `WAIT` 등), 중첩되었거나 같은 호출에 `EXEC`나 `DISCARD`가 없는 `MULTI`.
    - `FLUSHDB`, `KEYS` 같은 데이터 명령은 게이트를 통과함
4. **실행**
    - 호출은 직렬로 실행되며, 대상마다 유휴 연결 하나를 60초 동안 두고 재사용 전에 `PING`을 보내 한 번 재연결하며, 사용자 명령은 재시도하지 않음
    - I/O, 프로토콜, 시간 초과 실패나 취소, `MULTI`, `WATCH`가 있었던 연결은 재사용하지 않고 닫음
    - 응답 대기는 호출 마감이나 취소 시점에 끝남
    - cluster redirect(`MOVED`, `ASK`)는 따라가지 않고 그대로 반환
5. **결과**
    - 명령마다 JSON 한 줄: `{"cmd":...,"reply":...}`, 오류 응답은 `{"cmd":...,"error":...}`
    - status 응답은 문자열, 정수는 number, nil은 `null`, 배열은 배열이며, bulk 텍스트는 UTF-8이면 문자열, 아니면 `{"base64":...}`
    - `scanAll`이면 scan 줄의 reply가 `{"cursor":...,"items":[...]}` 형태
    - `scanAll`이 중간에 멈추면 반환된 `cursor`로 다시 호출해 이어 갈 수 있으며, 같은 항목이 두 번 나올 수 있음. 빠지는 항목은 줄에 `note`가 있을 때만 있음
    - 잘린 첫 페이지는 더 작은 `COUNT`로 다시 읽음. Redis가 한 페이지로 돌려주는 작은 hash처럼 `COUNT 1`에서도 잘리는 페이지는 나머지를 잃음: `note`가 빠지거나 잘린 항목 수, 그 페이지의 커서, 그리고 더 큰 `maxItems`, `HGET`, `ZRANGE`, 더 좁은 `MATCH` 같은 해결 방법을 알려 줌
    - 같은 호출의 앞선 응답이 출력 예산을 다 쓴 경우처럼 아무것도 읽지 못한 scan은 커서 대신 `{"cmd":...,"error":"nothing was read: ..."}`를 반환함. `errorCount`에 세며, 뒤 명령은 계속 실행됨
    - 트랜잭션 밖의 오류 응답은 `[stopped: command N returned an error; M later command(s) were not sent]`와 함께 batch를 멈춤
    - `maxItems`, 출력 예산의 절반, 출력 예산 중 하나에서 잘린 응답은 `truncated: true`를 보고하며, 메타데이터에는 `target`, `db`, `commandCount`, `executed`, `errorCount`, `truncated`, `elapsedMs`가 담김
6. **보안 한계**
    - 연결이 TLS 없는 평문 TCP라 명령과 응답이 암호화 없이 네트워크를 지나므로 신뢰할 수 있는 네트워크에서만 사용
    - 읽기 전용 모드가 없어 쓰기와 삭제가 바로 적용되므로 바꾸기 전에 먼저 읽음
    - 도구에는 필요한 권한만 가진 Redis 계정(`user`)을 줌

### 10. 프로세스

1. **list-processes**
    - Windows에서만 실행 중인 프로세스를 나열하며, `tools/list`에도 Windows에서만 포함되고 다른 OS의 호출은 오류를 반환
    - `wtsapi32`로 서버 안에서 프로세스 표를 읽으므로 자식 프로세스를 띄우지 않음
    - `name`: 이미지 이름에 대한 대소문자 무시 glob(`*`, `?`), 점이 없는 패턴은 `.exe`를 뺀 이름과도 일치하며, 빈 `name`은 필터가 없는 것과 같음
    - `pids`: 정확히 일치하는 PID, `name`과 AND로 결합
    - `maxResults`: 1-2000, 기본 200
2. **출력**
    - 첫 줄은 `N of M processes`: 나열한 행이 N개, 조건에 맞는 프로세스가 M개. 행이 잘리면 같은 줄에 걸린 한도와 해결 방법을 적음
    - 이어서 `PID\tNAME\tMEM_KB\tSESSION` 헤더 한 줄과 프로세스당 한 줄이 나오며, 이름이 없는 세션은 `id N`으로 표시
    - 일치하는 항목이 없어도 오류가 아니며, 결과는 헤더 줄과 `0 processes`이고, `*`나 `?`가 없는 `name`이면 그 줄에 그 글자를 포함하는 실행 중인 이름도 다섯 개까지 나열
    - structured 결과에 `count`, `truncated`, `processes`를 담음. lossless 모드에서는 행을 텍스트로 한 번만 보내고, `[meta]`에 `count`와, 행이 잘렸을 때 `truncated`를 담음

### 11. 파라미터

1. **표기**
    - 줄마다 도구 입력 스키마의 모든 파라미터를 나열하며, 호출 수준 파라미터가 먼저, `items[]` 항목 하나의 필드가 그다음
    - 괄호 안은 필수 표시 또는 기본값이고, 기본값이 없는 boolean은 꺼짐이며, 생략하면 smart-case인 `search-file-contents`, `find-paths-by-attributes`의 `ignoreCase`만 예외
    - 모든 도구는 `args_path`, `args_offset` (0), `args_length`도 받으며, 큰 인자 절에서 설명
    - `tools/list`는 길이를 줄이려고 다음 키를 싣지 않으며, 보내면 그대로 받음:
        1) `args_path`, `args_offset`, `args_length`와, 파일의 구간을 정하는 모든 `_offset`, `_length`, `messageOffset`, `messageLength` 키;
        2) 항목 안에서는 `read-whole-files`의 `isUrl`, `allowMissing`, `read-file-lines`의 `allowMissing`, `search-file-contents`의 `encoding`, `pattern_path`, `timeout_ms`, `wordMatch`, `find-paths-by-attributes`의 `empty`, `minDepth`, `timeout_ms`, `search-web`의 `engine`, `lang`, `fetchTop`, `fetchChars`, `timeoutMs`, `fetch-page-text`의 `timeoutMs`, `maxBytes`, `userAgent`, `fallback`, `download-url-to-file`의 `maxBytes`, `timeoutMs`;
        3) 호출 수준에서는 `search-file-contents`, `find-paths-by-attributes`, `get-path-info`, `write-file`, `edit-lines-by-number`의 `root`, `search-web`의 `items`, `query`, `lang`, `timeoutMs`, `fetch-page-text`의 `fallback`, `maxBytes`, `maxRedirects`, `timeoutMs`, `userAgent`.
    - `paths`와 `items`를 모두 받는 도구에는 하나만 주면 되고, 둘 다 주면 양쪽 항목을 모두 처리
2. **파일과 디렉터리**
    - `read-whole-files`: `root`, `paths`, `allowMissing`, `items`; 항목: `path` (필수), `isUrl`, `offset` (0), `length`, `pages`, `allowMissing`
    - `read-file-lines`: `root`, `paths`, `allowMissing`, `items`; 항목: `path` (필수), `start_line` (1), `line_count`, `tail_lines`, `allowMissing`
    - `write-file`: `root`, `items`; 항목: `path` (필수), `content`, `content_path`, `content_offset` (0), `content_length`, `mode` (rewrite)
    - `create-folder`: `paths`
    - `show-folder-tree`: `allowMissing`, `items`; 항목: `path` (필수), `depth` (2), `maxEntries`, `excludePatterns`, `includeFiles` (true), `noDefaultExcludes`
3. **경로**
    - `copy-path`: `items`; 항목: `source` (필수), `destination` (필수), `recursive`, `force`
    - `move-path`: `items`; 항목: `source` (필수), `destination` (필수), `force`
    - `delete-path-permanently`: `paths`, `recursive`, `force`, `items`; 항목: `path` (필수), `recursive`, `force`
    - `get-path-info`: `root`, `paths`, `allowMissing`, `lines`, `hash`
4. **편집**
    - `replace-text-block`: `root`, `items`; 항목: `file_path` (필수), `old_string`, `old_string_path`, `old_string_offset` (0), `old_string_length`, `new_string`, `new_string_path`, `new_string_offset` (0), `new_string_length`, `expected_replacements` (1), `replace_all`, `dryRun`
    - `edit-lines-by-number`: `root`, `items`; 항목: `file_path` (필수), `start_line` (필수), `end_line`, `replacement`, `replacement_path`, `replacement_offset` (0), `replacement_length`, `after`, `expected_lines`, `dryRun`
    - `replace-pattern-in-files`: `items`; 항목: `file_path` (필수), `pattern`, `pattern_path`, `pattern_offset` (0), `pattern_length`, `replacement`, `replacement_path`, `replacement_offset` (0), `replacement_length`, `mode` (regex), `ignoreCase`, `dotAll`, `wordMatch`, `maxReplacements` (0), `expectedReplacements`, `lang`, `timeout_ms` (25000), `dryRun`
    - `compare-two-files`: `items`; 항목: `path` (필수), `otherPath`, `content`, `content_path`, `content_offset` (0), `content_length`, `contextLines` (3, 최대 10000), `ignoreWhitespace`, `algorithm` (myers)
5. **검색**
    - `search-file-contents`: `root`, `items`; 항목: `path` (필수), `pattern`, `pattern_path`, `pattern_offset` (0), `pattern_length`, `filePattern`, `excludePatterns`, `ignoreCase`, `literal`, `wordMatch`, `multiline`, `contextLines` (2), `beforeLines`, `afterLines`, `maxResults`, `maxColumns` (500), `includeHidden`, `respectGitignore` (true), `noDefaultExcludes`, `encoding`, `timeout_ms` (25000)
    - `find-paths-by-attributes`: `root`, `items`; 항목: `path` (필수), `pattern`, `glob`, `fullPath`, `ignoreCase`, `type` (any), `extension`, `size`, `changedWithin`, `changedBefore`, `empty`, `minDepth`, `maxDepth`, `includeHidden`, `respectGitignore` (true), `noDefaultExcludes`, `excludePatterns`, `followLinks`, `sortBy` (path), `lines`, `details`, `maxResults`, `timeout_ms` (25000)
6. **Git**
    - `show-git-status`: `path` (필수), `includeUntracked` (true)
    - `stage-git-changes`: `path` (필수), `paths`, `all`, `update`, `force`
    - `commit-git-staged`: `path` (필수), `message`, `messagePath`, `messageOffset` (0), `messageLength`, `name`과 `email`을 담는 `author`, `amend`, `allowEmpty`, `noVerify`, `filesToStage`
    - `amend-git-commit`: `path` (필수), `message`, `messagePath`, `messageOffset` (0), `messageLength`, `name`과 `email`을 담는 `author`, `resetAuthor`, `allowEmpty`, `noVerify`, `filesToStage`
    - `show-git-diff`: `path` (필수), `source`, `target`, `paths`, `staged`, `nameOnly`, `stat`, `check`, `contextLines`
    - `show-git-revision`: `path` (필수), `object`, `objects`, `filePath`, `format`, `stat`
7. **웹**
    - `search-web`: `query`, `queries`, `maxResults` (10), `engine` (auto), `lang`, `fetchTop` (0), `fetchChars` (3000), `timeoutMs` (15000), `items`; 항목: `query` (필수), `maxResults`, `engine`, `lang`, `fetchTop`, `fetchChars`, `timeoutMs`
    - `fetch-page-text`: `url`, `dump` (markdown), `timeoutMs` (20000), `maxBytes` (20000000), `maxRedirects` (5), `userAgent`, `offset` (0), `maxChars`, `fallback` (true), `items`; 항목: `url` (필수), `dump`, `timeoutMs`, `maxBytes`, `userAgent`, `offset`, `maxChars`, `fallback`
    - `convert-html-to-text`: `items`; 항목: `html`, `path`, `dump` (markdown), `baseUrl`
    - `download-url-to-file`: `maxBytes` (200000000), `timeoutMs` (20000), `maxRedirects` (5), `userAgent`, `items`; 항목: `url` (필수), `path` (필수), `maxBytes`, `timeoutMs`, `overwrite`
8. **데이터베이스와 프로세스**
    - `query-mysql-readonly`: `sql`, `sql_path`, `maxRows`, `timeout_ms`
    - `run-sqlite-sql`: `path` (필수), `sql`, `sql_path`, `params`, `namedParams`, `readOnly`, `create`, `transaction`, `maxRows` (1000), `timeout_ms` (30000)
    - `run-redis-command`: `commands` (필수), `target`, `db`, `scanAll`, `maxItems`, `timeout_ms`
    - `list-processes`: `name`, `pids`, `maxResults` (200)

---

## 사용법

### 1. Batch 입력

1. **종류별 한 번 호출**
    - 같은 종류의 대상은 한 번의 호출에 모두 담음
    - 읽기 batch는 3-8개 파일 정도로 유지하고 더 큰 집합은 나눔
    - 큰 항목은 그 항목만 잘리고 호출 자체는 거부되지 않음
    - 예외는 큰 이미지 여러 장처럼 응답 한 줄이 15 MiB를 넘는 경우뿐이며, 더 적거나 작은 항목을 요청하라는 오류로 대체됨

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read-whole-files","arguments":{"paths":["src/main.rs","src/lib.rs","Cargo.toml"]}}}
```

### 2. 인자 검사

1. **스키마 검사**
    - 모든 호출은 실행 전에 도구의 입력 스키마와 비교하므로, 잘못된 항목이 하나라도 있으면 batch 전체를 실행하지 않음
    - 거부 메시지는 `Nothing ran: `으로 시작하고 `items[1].dryrn`처럼 키 위치를 밝히며, 가장 비슷한 키를 제안하거나 받는 키를 나열
2. **형태 보정**
    - 뜻이 하나로 분명한 흔한 실수는 거부하지 않고 고쳐서 실행:
        1) 단일 flat 작업, `items` 객체 하나, 경로 문자열 목록은 `items[]`로 바꿈;
        2) `items` 옆에 둔 옵션은 모든 항목에 적용. `read-whole-files`와 웹 도구의 항목은 `allowMissing`이나 `timeoutMs`처럼 도구 자체에도 있는 옵션을 자기 값으로 바꿀 수 있고, 그 밖에 항목의 값이 다르면 거부;
        3) 키 이름은 대소문자, `_`, `-`를 구분하지 않고 흔한 alias도 받음(`file_path`와 `path`, `from`/`to`, `force` 대신 `overwrite`, `filePattern` 대신 `glob`, `depth` 대신 `maxDepth`, `afterLines`, `beforeLines`, `contextLines` 대신 `-A`, `-B`, `-C`, `run-sqlite-sql`에서만 `path` 대신 `database`, `db`, `file`, `db_path`);
        4) `"true"`, 숫자 문자열, JSON 문자열로 인코딩한 배열과 객체는 파싱하고, `paths`, `queries`, `filesToStage`, `objects`의 비어 있지 않은 문자열 하나는 항목 하나짜리 목록으로 바꾸고(`queries` 말고는 쉼표나 줄바꿈으로 이은 글은 거부), `excludePatterns` glob 하나나 `pids` 숫자 하나도 목록으로 바꾸며, `hash` 같은 선택값은 감싼 따옴표를 벗기고, `null`은 주지 않은 것으로 봄;
        5) `read-file-lines`는 `end_line`도 받지만 `tail_lines`와 함께는 받지 않고, `read-whole-files`에 줄 관련 키를 주면 거부하며 그 도구를 안내;
        6) flat으로 보낸 Redis 명령 하나는 배열로 감싸고 숫자는 문자열로 바꿈;
        7) 다른 필드가 같은 입력을 지정하면 빈 `[]`나 `""`는 주지 않은 것으로 보고, `mode: ""` 같은 빈 선택값은 기본값으로 봄.
    - 빈 대상만 보내면 `paths is empty`처럼 거부하고, `content: ""`, `replacement: ""` 같은 빈 글은 값으로 그대로 씀

### 3. 경로

1. **해석 방식**
    - 절대 경로 권장
    - 상대 경로는 서버 작업 디렉터리 기준으로 해석하며, `read-whole-files`, `read-file-lines`, `write-file`, `replace-text-block`, `edit-lines-by-number`, `search-file-contents`, `find-paths-by-attributes`, `get-path-info`에서 `items`나 `paths` 옆에 `root`(`cwd`, `base`, `baseDir`도 같음)를 주면 그 폴더 기준
    - `root`는 절대 경로만 받고(`.`은 주지 않은 것으로 봄), 항목의 상대 `content_path`, `old_string_path` 같은 본문 파일 경로에도 붙고(`args_path` 제외), `path` 없는 `search-file-contents`, `find-paths-by-attributes` 항목은 `root`를 검색. `items` 항목 안에 넣은 `root`는 그 항목에만 적용
    - 맨 앞의 `~`는 홈 디렉터리로 확장
    - Windows에서는 `/c/work/a.txt` 같은 Git Bash 드라이브 경로를 `C:\work\a.txt`로 해석
    - `"C:/work/a.txt"`처럼 같은 따옴표로 감싼 경로는 안쪽 값이 절대 경로면 따옴표를 벗겨서 해석함, 일부 모델이 따옴표를 남긴 JSON 문자열을 보내기 때문
    - 읽을 경로에 `http://`나 `https://` 주소를 주면 거부하고, 오류에서 `fetch-page-text`, `isUrl: true`를 쓴 `read-whole-files`, `download-url-to-file`을 안내
2. **없는 경로**
    - 경로가 없으면 파일·경로·검색·git 도구와 `convert-html-to-text`, `run-sqlite-sql`은 가장 가까운 기존 폴더, 이름이 가장 비슷한 항목, 폴더 한 단계 거리에서 찾은 같은 이름을 알려 줌
    - `content_path`, `old_string_path`, `pattern_path`, `messagePath`, `sql_path` 같은 필드별 파일과 `args_path` 파일에도 같은 안내가 붙음
    - `run-sqlite-sql`은 `Database file not found`에 이 안내를 더하고, 끝은 그대로 `pass create:true to create it`
    - 새로 만드는 `write-file` 대상과 `create: true`로 여는 데이터베이스에는 안내가 없음
3. **접근 범위**
    - 허용 루트 제한이 없어 프로세스 사용자가 접근 가능한 모든 경로에 닿음
    - git 도구는 호출마다 명시적 `path` 필요

### 4. 큰 인자

1. **인자 파일**
    - 모든 도구는 JSON 파일에서 인자를 읽을 수 있음: `{"args_path":"/abs/path/to/args.json"}`
    - 선택적 `args_offset`/`args_length`로 그 파일의 구간 지정, 파일 앞의 UTF-8 BOM은 허용
2. **필드별 파일**
    - 큰 값은 `content_path`, `old_string_path`, `new_string_path`, `replacement_path`, `pattern_path`, `messagePath`, `sql_path`로 전달 가능
    - 본문과 그 파일 중 하나만 주며, 파일 없이 offset이나 length만 주면 거부
    - `sql_path`를 빼면 `content_offset`/`content_length`, `messageOffset`/`messageLength`처럼 짝이 되는 offset과 length로 그 파일의 구간을 문자 단위로 지정

---

## 응답

### 1. Envelope

1. **형태**
    - 기본 `off` 모드에서 모든 호출은 compact envelope 하나를 반환: `{data, durationMs}`, 실패 시에만 `error` 추가
    - lossless 모드와 lossless 호스트 프로필은 대신 `content` 평문을 반환하며, 호스트 프로필과 설정 절에서 설명
2. **필드**
    - `data.content`: 결과 본문(파일 내용, 검색 줄, diff, 목록)을 정확히 한 번 담음
    - `data.structuredContent`: 도구별 메타데이터(개수, 경로, backend)만 담고 본문은 중복하지 않음
    - `durationMs`: 도구 실행 시간
    - `_meta.fsMcpResult`: 상태, 실행 시간, content type, structured content 존재 여부
    - `isError`: 도구 실패 시 설정
3. **Batch 결과**
    - batch 도구는 항목별 `{index, ok, data}`와 `succeededCount`, `failedCount`, `totalCount`를 추가
    - 모든 항목이 실패할 때만 batch 전체를 오류로 표시
    - batch의 image 블록(`read-whole-files` 이미지, 변환된 이미지 포함)은 최상위 `content`에 항목 순서대로 붙고, 그 항목의 본문 줄은 `- [i] OK <path> (<mime>, N bytes)` 형태
    - `write-file`, `replace-text-block`, `edit-lines-by-number`, `create-folder`, `copy-path`, `move-path`, `delete-path-permanently`는 성공 항목마다 한 줄에 요청이 말하지 않은 것만 담음: 1이 아닌 치환 수, 줄 범위와 새 줄 수, 쓴 byte 수, 레거시 인코딩, 바뀐 인코딩이나 줄바꿈 형식, `already absent`
    - lossless 모드에서는 요청한 경로가 상대 경로이거나 `~`로 시작하거나 Git Bash 경로면 이 줄과 없는 경로의 `get-path-info` 줄에 `at <resolved path>`를 덧붙임
    - 경로와 메모가 같은 이웃 성공 항목은 `- [1-3] OK <path>`처럼 한 줄로 합치며, 실패 항목은 항상 자기 줄에 전체 사유를 담음

### 2. 호스트 프로필

1. **판별**
    - `initialize` 때 `clientInfo.name`을 정확히 일치로 비교해 이후 호출에 그 호스트 프로필을 적용하고, 새 `initialize`가 오면 교체
    - `initialize`마다 stderr에 한 줄 기록: `rust-fs-mcp: initialize client="<name>" version="<ver>" protocol="<requested>" host=<host>`
2. **프로필**
    - 형식: 클라이언트 이름, 호스트, 결과 형태, 출력 예산
        1) `codex-mcp-client`: Codex, lossless, 30,000 byte
        2) `Code - OSS`, `Visual Studio Code`, `Visual Studio Code - Insiders`: VS Code의 GitHub Copilot, lossless, 30,000 byte
        3) `copilot-cli`: GitHub Copilot CLI, lossless, 19,000 byte
        4) `gemini-cli-mcp-client`: Gemini CLI, lossless, 30,000 byte
        5) `opencode`: OpenCode, lossless, 30,000 byte
        6) `claude-code`와 그 밖의 이름: 기본 envelope, 30,000 byte
    - 서버는 `instructions`를 보내지 않음, `tools/list`의 도구마다 설명(대신하는 명령, 묶음 호출법, 실패 조건, 더 맞는 이웃 도구)이 붙고 이름과 형식만으로 뜻을 알 수 없는 매개변수에만 짧은 설명이 붙으며, 전체 안내는 `docs/<host>/FS.md`에 있음
3. **이유**
    - Claude Code는 직렬화한 `structuredContent`를 모델에 넘기므로 기본 envelope에서도 본문이 그대로 전달됨
    - Gemini CLI는 `content`만 읽고, OpenCode는 비어 있지 않은 `content`를 쓰고, VS Code는 텍스트 대신 직렬화한 `structuredContent`를 보여 주고, Codex는 `structuredContent`를 우선해 이미지를 버리므로, 이 호스트들에는 본문을 `content`로 보냄
    - Copilot CLI는 20 KiB를 넘는 도구 출력을 파일로 저장하고 모델에는 경로와 미리보기만 주므로 예산을 그보다 낮게 둠
4. **확인한 이름**
    - 2026-11-07 실제 호스트 실행에서 `claude-code`(Claude Code 2.1.318), `codex-mcp-client`(Codex 0.166.0), `copilot-cli`(Copilot CLI 1.0.107), `gemini-cli-mcp-client`(Gemini CLI 0.67.0), `opencode`(OpenCode 2.2.5)를 기록함
    - VS Code는 실행하지 않았고, `Code - OSS`는 VS Code 소스, 공식 이름 두 개는 문서화된 제품 이름 기준임
    - `gemini mcp list`는 `mcp-test-client`라는 테스트 클라이언트로 연결만 확인해 기본 envelope를 받고, 실제 Gemini CLI 세션은 `gemini-cli-mcp-client`를 보냄
    - 일치하지 않는 이름은 기본 envelope로 동작하며, stderr 줄에서 호스트가 실제로 보내는 이름을 확인할 수 있음

### 3. 출력 예산

1. **기본값**
    - 결과를 서버에서 30,000 byte(Copilot CLI는 19,000 byte)로 제한해 Claude Code 기본 25,000 token 같은 호스트 출력 한도 아래에 머묾
2. **적용 순서**
    - 먼저 찾은 값을 사용:
        1) config.toml의 `output.max_bytes`;
        2) 레거시 환경 변수 `RUST_FS_MCP_OUTPUT_BYTES`;
        3) `MAX_MCP_OUTPUT_TOKENS`에 token당 1.2 byte를 곱한 값;
        4) 호스트 프로필 기본값(Copilot CLI 19,000 byte).
    - 아무 값도 없으면 30,000 byte
    - 설정한 값은 4,096-1,000,000 byte 범위로 맞춤
    - `tools/list`의 `anthropic/maxResultSizeChars` `_meta`는 연결된 호스트와 관계없이 항상 Claude Code 예산을 씀
3. **잘림 처리**
    - 초과 본문은 그 자리에서 자르고 안내 문구와 `outputTruncated`를 붙이며, 크기는 실제로 보내는 byte로 잼(lossless는 평문, 기본 envelope는 JSON escape 기준)
    - lossless 모드의 Claude Code에는 byte로는 예산을 넘어도 글자 수로는 넘지 않는 응답을 예산의 1.25배까지 온전히 보냄. Claude Code가 글자 수를 세기 때문이며, ASCII뿐인 텍스트는 여전히 `max_bytes`에서 잘림
    - batch에서는 작은 항목부터 온전히 두고 큰 항목들만 나눠 자름
    - 잘린 `read-whole-files` 항목은 `next: offset=N or start_line=M`으로 끝나고 `M`은 `read-file-lines`에 쓰는 값이며, PDF처럼 줄을 알 수 없으면 `start_line` 부분이 빠짐. 잘린 `fetch-page-text` 항목은 `next: offset=N`, 잘린 `read-file-lines` 항목은 `next: start_line=N`으로 끝남
    - 항목이 너무 많아 다 보일 수 없는 batch도 실패는 번호로 모두 나열하고(`failed items: 17, 20-30`), 내용을 뺀 성공 항목은 `not shown`으로 표시: 읽기는 그 항목만 다시 호출하고, 쓰기는 다시 실행하지 않음
    - 실패한 호출은 일반 `content` 텍스트에도 오류 사유를 담음

### 4. 설정

1. **파일 위치**
    - `~/.config/rust-fs-mcp/config.toml`, 프로세스당 한 번 읽으므로 수정 후 서버 재시작 필요
    - `RUST_FS_MCP_CONFIG`로 경로 변경, 빈 값이나 `none`이면 파일을 읽지 않음
    - 파일이 없으면 기본값 유지, 잘못된 키는 기본값을 유지하고 stderr에 경고를 출력하며, 일반 식별자가 아닌 키 이름은 `<hidden>`으로 표시
    - 모든 키에 설명을 단 예시: [docs/config.example.toml](docs/config.example.toml)
2. **Lossless 모드**
    - `compress = "lossless"`면 `structuredContent` 없이 `content` 평문 블록 하나로 반환, Claude Code는 둘 다 있으면 `content` 대신 `structuredContent`를 전달하기 때문
    - 본문은 JSON escape와 반복 메타데이터 없이 전달되고, 텍스트에 없는 structured 필드만 `[meta] {...}` 한 줄로 붙음
    - `[meta]`에는 `finalUrl`, `replace-pattern-in-files`의 `replacements`, 잘린 batch 항목의 `truncated` 표시(잘린 `show-folder-tree` 항목은 자기 `truncated: true`를 그대로 보여 줌)처럼 텍스트가 이미 말한 필드, `truncated: false` 같은 꺼진 표시, 파일 전체를 보여 준 `read-whole-files`의 크기를 싣지 않으며, Batch 결과에 적은 쓰기 도구의 성공 항목에는 아예 붙지 않음
    - 실행 시간과 상태는 `_meta.fsMcpResult`로 이동
    - 결과 본문은 바꾸지 않으므로 정확한 내용 보장은 그대로 유지
    - `compress = "off"`면 모든 호스트에 기본 envelope를 강제하고, `compress`를 비워 두면 호스트 프로필을 따름
3. **MySQL 연결**
    - `host`와 `user`를 갖춘 `[mysql]` 절이 `query-mysql-readonly`를 켜며, 두 키 중 하나라도 없으면 도구는 꺼진 채로 stderr에 경고를 출력함
    - `port` 기본값은 3306이고, `database`는 선택 항목인 기본 스키마임
    - 비밀번호는 설정된 출처 중 다음 순서로 먼저 오는 것을 씀:
        1) `password_env`, 비밀번호를 담은 환경 변수의 이름;
        2) `password_dpapi`, 현재 사용자가 Windows DPAPI로 봉인한 파일;
        3) `password`, 설정 파일의 평문이며 권장하지 않음.
    - `connect_timeout_ms`(기본 10000)는 TCP 연결 시간을 제한함
    - `query_timeout_ms`(기본 10000)와 `max_rows`(기본 1000)는 `timeout_ms`, `maxRows` 인자의 기본값이자 상한임
    - `password_dpapi`는 Windows에서만 동작하며, 다른 플랫폼은 `password_env`를 안내하는 오류를 냄

```toml
[output]
compress = "lossless" # "off" | "lossless", 비우면 호스트 프로필을 따름
max_bytes = 30000 # RUST_FS_MCP_OUTPUT_BYTES 환경 변수 대체

[mysql]
host = "db.example.invalid" # 필수
port = 3306 # 기본 3306
user = "reader" # 필수
database = "sample_db" # 선택, 기본 스키마
password_env = "SAMPLE_DB_PASSWORD" # 1순위: 환경 변수 이름
# password_dpapi = "~/.config/rust-fs-mcp/mysql-password.dpapi" # 2순위: Windows DPAPI 파일
# password = "..." # 3순위: 평문, 권장하지 않음
connect_timeout_ms = 10000 # 기본 10000
query_timeout_ms = 10000 # 기본 10000, timeout_ms 상한
max_rows = 1000 # 기본 1000, maxRows 상한
```

4. **Redis 연결**
    - `[redis]` 절은 대상 `default`이고, `[redis.<name>]` 절마다 이름 있는 대상이 하나 더해지며, 이름은 영문자, 숫자, `_`, `-` 1-32자이고 그 밖의 절 이름은 경고와 함께 무시됨
    - `host`는 필수이며, 없는 대상은 꺼진 채로 stderr에 경고를 출력하고, `run-redis-command`는 유효한 대상이 하나라도 있을 때만 노출됨
    - `port` 기본값은 6379, `user`는 선택, `db`(기본 0)는 호출에서 `db`를 주지 않을 때 쓰는 논리 데이터베이스
    - 비밀번호는 MySQL과 같은 순서로 설정된 출처 중 먼저 오는 것을 씀: `password_env`, `password_dpapi`, `password`
    - `connect_timeout_ms`(기본 10000)는 TCP 연결 시간을 제한함
    - `command_timeout_ms`(기본 10000)와 `max_items`(기본 1000)는 `timeout_ms`, `maxItems` 인자의 기본값이자 상한임

```toml
[redis.local]
host = "127.0.0.1" # 필수
port = 6379 # 기본 6379
# user = "reader" # 선택
db = 0 # 기본 0
password_env = "SAMPLE_REDIS_PASS" # 1순위: 환경 변수 이름
connect_timeout_ms = 10000 # 기본 10000
command_timeout_ms = 10000 # 기본 10000, timeout_ms 상한
max_items = 1000 # 기본 1000, maxItems 상한
```

5. **DPAPI 비밀번호 파일**
    - 서버를 실행하는 Windows 사용자로 비밀번호를 한 번 봉인하며, DPAPI가 파일을 그 사용자에 묶으므로 다른 계정은 풀 수 없음
    - 스크립트는 비밀번호를 화면에 표시하지 않고 읽어 봉인한 byte만 기록하며, 대상 디렉터리는 미리 있어야 함
    - 스크립트가 쓴 파일 경로를 `password_dpapi`에 지정함

```powershell
Add-Type -AssemblyName System.Security
$secure = Read-Host -AsSecureString "MySQL password"
$bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
$plain = [Text.Encoding]::UTF8.GetBytes([Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr))
[Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
$sealed = [Security.Cryptography.ProtectedData]::Protect($plain, $null, 'CurrentUser')
[IO.File]::WriteAllBytes("$HOME\.config\rust-fs-mcp\mysql-password.dpapi", $sealed)
```

6. **웹 전송**
    - `[web]`의 모든 키는 선택이고, 잘못된 값은 stderr 경고와 함께 기본값을 유지함. `profile`, `proxy`, `identity_retry`는 `wreq` 전송에서만 동작하며, 각 키가 요청에 미치는 영향은 [웹](#6-웹)에 있음
    - `transport`는 `"wreq"`(기본) 또는 `"ureq"`이고, `--no-default-features` 빌드에는 `ureq`만 있음
    - `profile`은 `"chrome149"`(기본) 또는 `"chrome148"`이고, 그 밖의 `chrome<digits>` 이름은 받아들이되 `chrome149`로 실행됨
    - `proxy`는 `"http://127.0.0.1:8080"` 같은 proxy URL이고, 빈 값은 없음을 뜻함
    - `identity_retry`(기본 `true`)는 단순 HTTP 403 뒤에 한 번 더 요청함
    - `browser`(기본 `false`)를 켜면 `fetch-page-text`가 거부당했거나 스크립트로 그리는 페이지를 설치된 Chrome, Chromium, Brave, Vivaldi로 창 없이 빈 프로필에서 엶. Reddit처럼 JavaScript 검사로 답하는 사이트를 읽으려면 `true`로 설정하며, `proxy`가 설정된 동안에는 효과가 없음

```toml
[web]
transport = "wreq" # "wreq" | "ureq"
profile = "chrome149" # 기본값, 또는 "chrome148"
# proxy = "http://127.0.0.1:8080" # 선택, 빈 값이나 생략 = 없음
identity_retry = true # 순수 403이면 buffered GET에서 대체 프로파일로 1회 재시도
browser = true # 기본 false, 거부당했거나 스크립트로 그리는 페이지를 설치된 브라우저로 엶
```

7. **미리 올리는 도구**
    - `[tools]` `defer`는 스키마를 미루는 호스트가 필요할 때 불러올 도구 이름을 한 줄에 적은 목록이며, 비워 두면 `alwaysLoad` 집합의 모든 도구를 처음부터 올림
    - 미룬 도구도 목록에 남고 호출할 수 있으며, 목록에 없는 도구 이름은 stderr에 한 줄을 남기고 무시함

```toml
[tools]
defer = ["show-git-revision", "compare-two-files"] # 필요할 때 불러옴, 생략하면 전체를 처음부터 올림
```

---

## 네트워크와 개인정보

1. **접속하는 때**
    - 서버는 호출이 요구할 때만 접속함: `search-web`, `fetch-page-text`, `download-url-to-file`, `isUrl`을 쓴 `read-whole-files`, `query-mysql-readonly`, `run-redis-command`
    - 사용 정보를 보내지 않고, 웹 도구에는 계정이나 API 키가 필요 없음. 사이트가 설정한 쿠키는 메모리에만 두며 서버가 끝나면 사라짐
2. **검색 엔진**
    - `search-web`은 query 문장을 외부 검색 엔진에 보냄: Google(`cse.google.com`)이 먼저이고, DuckDuckGo(`html.duckduckgo.com`), Yandex(`yandex.com`), Seznam(`search.seznam.cz`)은 앞선 엔진에서 결과가 없을 때만 차례로 보냄
    - 따라서 query 하나가 최대 네 서비스에 갈 수 있으며, `engine`을 지정하면 그 엔진에만 감
    - 엔진 하나가 실패하면 연결할 수 있는 곳을 알아보려고 뒤 엔진들에 query 없이 빈 연결을 엶
    - `fetchTop`은 상위 결과의 페이지에도 요청함
3. **페이지와 다운로드**
    - `fetch-page-text`는 지정한 사이트와 그 사이트가 redirect하는 호스트에 접속하며, `download-url-to-file`과 `isUrl`을 쓴 `read-whole-files`는 그 밖의 곳에 접속하지 않음
    - 사이트가 연결을 버린 뒤에는 차단된 사이트인지 네트워크 단절인지 가리려고, 전에 답한 공개 호스트 최대 4곳과 그 사이트에 빈 연결을 다시 엶
    - 사이트가 요청을 거부하면 `fetch-page-text`는 다른 브라우저 이름으로 한 번 더 요청함
    - 기본은 꺼져 있지만 `[web]`에 `browser = true`가 있으면 설치된 브라우저로 페이지를 열 수도 있음. 그 브라우저는 페이지의 스크립트를 실행하고 페이지에 든 자원을 불러오므로 분석·광고 호스트 같은 제3자가 접속 주소를 볼 수 있음. 빈 프로필로 시작하므로 로그인, 쿠키, 방문 기록은 전달되지 않음
    - 이 요청들로 읽을 수 있는 페이지를 얻지 못하거나 브라우저가 6초 안에 결과를 내지 못하면 페이지 주소를 Wayback Machine(`web.archive.org`)에 보냄
    - 거부당한 URL에 자격 증명이나 토큰류 query 키가 있으면 Wayback Machine에 보내지 않음. URL 경로 안에 든 비밀값은 알아보지 못하므로 그런 URL에는 `fallback: false`를 씀
    - `fallback: false`는 이 단계를 모두 끔. 단순 HTTP 403이면 같은 사이트에 한 번 더 요청할 수 있으며, 이는 `[web]`의 `identity_retry = false`로 끔
4. **데이터베이스**
    - `query-mysql-readonly`와 `run-redis-command`는 config.toml의 호스트에만 접속하며 TLS를 쓰지 않음

---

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
    - 링크 가능한 호스트에서 타깃을 추가하고 `--target`을 지정, 릴리스 워크플로는 각 타깃을 해당 OS runner에서 빌드함

```bash
rustup target add aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin
```

---

## 한계

1. **Git**
    - git 도구는 PATH의 `git`이 필요하며 프로세스 내장 git object store는 없음
    - 동작은 설치된 git 버전을 따르며 submodule, rename 감지 기본값도 포함
    - 소유권은 git의 `safe.directory` 규칙을 따르고, `core.worktree`가 다른 곳을 가리키는 저장소는 읽을 수만 있고 쓸 수는 없음
2. **웹**
    - 스크립트로 그리는 페이지는 `[web]`에 `browser = true`를 둔 `fetch-page-text`와 설치된 Chromium 계열 브라우저로만 읽을 수 있음. 둘 중 하나가 없거나 `[web] proxy`를 설정하면 그런 페이지는 읽지 못하며, 클릭·입력·로그인하는 도구는 없음
    - 브라우저 에뮬레이션과 fallback 단계로 더 많은 사이트를 읽지만 모든 사이트 접근을 보장하지는 못하며, CAPTCHA는 풀지 않음
    - 검색 엔진은 공식 인터페이스 없이 읽으므로, 화면 구성이 바뀌거나 거부당하면 업데이트 전까지 그 엔진을 쓰지 못할 수 있음
3. **ast-grep**
    - `replace-pattern-in-files` `mode: "ast"`는 ast-grep 탐색 순서로 찾은 `ast-grep` CLI가 필요하며(0.51.1로 검증), 없으면 이 mode는 설치 안내 오류를 반환하고 다른 도구는 영향 없음
    - Linux의 `sg`는 무관한 명령이므로 `sg`로 fallback하지 않음
    - `ast-grep`은 UTF-8만 파싱하므로 `mode: "ast"`는 BOM 없는 UTF-8만 받음
    - 사용자 정의 `lang`은 프로젝트 `sgconfig.yml`의 `languageGlobs`에 파일 확장자를 연결해야 함
    - `assert!`, `format!` 같은 Rust 매크로 인자는 token tree라 그 안에서는 패턴이 일치하지 않음
4. **fancy-regex**
    - `search-file-contents`, `replace-pattern-in-files`의 fancy-regex 항목은 worker 프로세스에서 실행되어 대기 worker 기준 항목당 약 3 ms가 더 들고(2026-11-11 실측: look-around 없는 검색 5.6 ms 대비 8.6 ms), 그 밖의 호출은 worker를 띄우지 않음
    - 첫 fancy-regex 작업 뒤에는 유휴 대기 worker 하나를 유지함: 다음 작업이 그것을 쓰고 대체 worker가 새로 뜨므로 유휴 worker는 최대 하나임
    - Windows에서는 worker를 `DETACHED_PROCESS`로 띄우므로 worker마다 console host가 뜨지 않음
5. **시간대**
    - Windows에서 `TZ`의 IANA 이름은 ICU(Windows 10 1703 이상)가 필요하며, 없으면 offset 없는 `find-paths-by-attributes` 날짜는 UTC로 대체하지 않고 오류
6. **MCP 범위**
    - 이 프로젝트는 도구에 집중하므로 서버는 `tools` capability만 선언하며, `resources/list`와 `resources/templates/list`는 여전히 빈 목록으로 응답하고 `logging/setLevel`도 응답함
7. **MySQL과 Redis**
    - 둘 다 TLS 없는 평문 TCP로 연결하며, 어느 게이트도 권한이 적은 데이터베이스 계정을 대신하지 못함. 준비할 것은 [데이터베이스](#7-데이터베이스)와 [Redis](#9-redis)의 보안 한계 항목에 있음
    - MySQL 인증은 `mysql_native_password`와 `caching_sha2_password`만 지원
    - Redis는 RESP2만 쓰고 `HELLO`는 보내지 않으며, cluster redirect는 따라가지 않고 그대로 반환
8. **SQLite**
    - `run-sqlite-sql`에는 문장 게이트가 없으며 읽기 전용 스위치는 `readOnly: true` 하나뿐이고, 프로세스 사용자가 열 수 있는 경로면 어디든 닿음
    - 확장 로딩과 `sqlite3` 셸 dot-command는 쓸 수 없고 `file:` URI는 거부

---

## 개발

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
    - `.cargo/config.toml`이 `RUST_FS_MCP_CONFIG=none`을 설정하고 출력 예산 환경 변수를 비우므로, `cargo test`는 개인 설정을 읽지 않음
    - 같은 파일이 `LIBSQLITE3_FLAGS`도 설정해 로컬 빌드에 SQLite 수학 함수를 넣으며, 이 함수가 필요한 테스트는 없음
3. **벤치마크**
    - 저장소의 `bench/results/`에 벤치마크 결과 스냅샷을 두며, 스냅샷과 벤치마크 스크립트는 crates.io 패키지에 들어가지 않음

---

## 라이선스

1. **Apache-2.0**
    - [LICENSE.md](LICENSE.md) 참조
