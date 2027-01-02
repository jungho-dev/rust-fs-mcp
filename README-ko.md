# rust-fs-mcp

## 개요

1. **소개**
    - AI 에이전트에게 파일, 검색, git, 웹, 데이터베이스 도구를 제공하는 [MCP](https://modelcontextprotocol.io)(stdio) 서버. Rust로 만든 실행 파일 하나로 동작함
    - Node, Python, `rg` 설치 불필요
2. **장점**
    - 묶음 처리: 호출 한 번으로 여러 파일을 병렬로 읽고, 찾고, 고침
    - 안전한 편집: 파일을 한 번에 교체하는 쓰기, `dryRun` 미리보기, CRLF 줄바꿈 유지, UTF-16과 EUC-KR/CP949 자동 처리
    - 크기를 제한한 응답: 긴 결과는 클라이언트 한도에 맞게 자르고 이어서 읽을 위치를 알림
    - 웹 접근: Chrome과 비슷한 요청, 거부당한 페이지의 대체 경로, 사설 주소 접속 차단
3. **지원 에이전트**
    - Claude Code, OpenAI Codex, GitHub Copilot(VS Code, Copilot CLI), Gemini CLI, OpenCode
    - 다른 MCP 클라이언트는 연결될 수는 있어도 지원 대상이 아님
4. **언어**
    - 영어 원문: [README.md](README.md)

---

## 빠른 시작

### 1. 설치

1. **crates.io**
    - 가벼운 빌드는 Rust 1.98 이상과 C 컴파일러만 필요함. 도구는 모두 들어 있고, 웹 요청의 Chrome 에뮬레이션만 빠짐
    - 전체 빌드는 `--no-default-features`를 빼고 실행하며 CMake, LLVM libclang, Git, x86_64 Windows에서는 NASM도 필요함: [소스에서 빌드](docs/development-ko.md#소스에서-빌드)

```bash
cargo install rust-fs-mcp --no-default-features
```

2. **빌드된 실행 파일**
    - Windows, macOS, Linux용(x86_64, ARM64) 압축 파일과 `.sha256sum` 파일이 [릴리스 페이지](https://github.com/jungho-dev/rust-fs-mcp/releases/latest)에 있음
    - 릴리스는 [crates.io](https://crates.io/crates/rust-fs-mcp)의 버전보다 오래된 것일 수 있으므로 버전을 먼저 비교함. 0.5.3 이전 릴리스는 [옛 도구 이름](CHANGELOG-ko.md#최근-변경)을 씀

### 2. 등록

1. **Claude Code**

```bash
claude mcp add --scope user rust-fs-mcp -- /absolute/path/to/rust-fs-mcp
```

2. **mcpServers 파일을 쓰는 클라이언트**
    - 서버는 인자를 받지 않음. Windows에서는 `rust-fs-mcp.exe`를 가리키고 경로를 `/`로 적음

```json
{
  "mcpServers": {
    "rust-fs-mcp": {
      "command": "/absolute/path/to/rust-fs-mcp"
    }
  }
}
```

### 3. 에이전트 안내서 불러오기

1. **용도**
    - 안내서마다 해당 에이전트의 등록 방법이 있고, 에이전트가 내장 도구보다 이 도구를 먼저 쓰게 함. 에이전트의 지침 파일에서 불러온 뒤 클라이언트를 재시작함
2. **안내서**
    - [Claude Code](docs/claude/FS.md): `CLAUDE.md`에서 import
    - [Codex](docs/codex/FS.md): `AGENTS.md`에 붙여 넣음
    - [GitHub Copilot](docs/copilot/FS.md): `.github/copilot-instructions.md`에 붙여 넣거나 Copilot CLI에서 import
    - [Gemini CLI](docs/gemini/FS.md): `GEMINI.md`에서 import
    - [OpenCode](docs/opencode/FS.md): `opencode.json`의 `instructions`에 등록

---

## 도구

1. **읽기와 쓰기**
    - `read-whole-files`: 텍스트, 이미지, PDF 텍스트를 여러 파일씩 읽음
    - `read-file-lines`: 줄 범위나 마지막 N줄을 읽음
    - `write-file`: 새로 만들기, 덮어쓰기, 이어 쓰기
2. **편집과 비교**
    - `replace-text-block`: 정확히 일치하는 텍스트 교체
    - `edit-lines-by-number`: 줄 교체, 삽입, 삭제
    - `replace-pattern-in-files`: 정규식, 문자 그대로, 구문 트리 기준 치환
    - `compare-two-files`: git 없이 만드는 unified diff
3. **검색**
    - `search-file-contents`: ripgrep 방식 내용 검색. 줄, 파일 이름, 개수, 일치한 부분 중 하나로 반환
    - `find-paths-by-attributes`: 이름, 크기, 시간, 종류로 찾기
4. **폴더와 경로**
    - `show-folder-tree`, `create-folder`, `get-path-info`, `copy-path`, `move-path`, `delete-path-permanently`
5. **Git**
    - `show-git-status`, `show-git-diff`, `show-git-revision`, `stage-git-changes`, `commit-git-staged`, `amend-git-commit`
6. **웹**
    - `search-web`: API 키 없이 Yandex, DuckDuckGo, Seznam, Google 검색
    - `fetch-page-text`: 페이지나 PDF를 읽기 쉬운 텍스트로 가져옴
    - `convert-html-to-text`: 이미 가진 HTML을 오프라인으로 변환
    - `download-url-to-file`: URL을 파일로 저장
7. **데이터베이스와 프로세스**
    - `run-sqlite-sql`: 로컬 SQLite 파일에 모든 SQL 실행
    - `query-mysql-readonly`: config.toml에 `[mysql]` 절이 있을 때만 노출
    - `run-redis-command`: config.toml에 `[redis]` 절이 있을 때만 노출
    - `list-processes`: Windows 전용
8. **호출 예시**
    - 도구별 인자, 기본값, 한도: [상세 설명서](docs/reference-ko.md#도구)

```json
{"name": "read-whole-files", "arguments": {"paths": ["src/main.rs", "src/lib.rs", "Cargo.toml"]}}
```

---

## 설정

1. **파일**
    - 선택 사항: `~/.config/rust-fs-mcp/config.toml`. 고친 뒤 서버를 재시작함
    - 모든 키와 설명: [config.example.toml](docs/config.example.toml), 자세한 내용: [설정](docs/reference-ko.md#4-설정)

```toml
[web]
browser = true # 거부당했거나 스크립트로 그리는 페이지를 설치된 Chromium 계열 브라우저로 엶

[mysql] # query-mysql-readonly를 켬
host = "db.example.invalid"
user = "reader"
password_env = "SAMPLE_DB_PASSWORD" # 환경 변수 이름
```

2. **선택 프로그램**
    - git 도구에는 `git`, PDF 텍스트에는 `pdftotext`, 이미지 변환에는 `magick`, 구문 트리 치환에는 `ast-grep`이 필요함. 나머지 도구는 이들 없이 동작함

---

## 안전

1. **로컬 접근**
    - 서버는 사용자 계정이 접근할 수 있는 모든 경로에 접근하며, 폴더 제한이 없음
    - 삭제는 되돌릴 수 없고, `run-sqlite-sql`과 `run-redis-command`의 쓰기는 바로 적용됨. 도구를 제한하려면 클라이언트의 권한 규칙을 사용함
2. **네트워크**
    - 사용 정보를 수집하지 않으며, 호출에 필요할 때만 접속함
    - `search-web`은 검색어를 검색 엔진에 보내고, `fetch-page-text`는 거부당한 페이지의 주소를 Wayback Machine에 보낼 수 있음. `fallback: false`로 끔
    - MySQL과 Redis 연결에는 TLS가 없으므로 신뢰할 수 있는 네트워크에서 권한이 적은 계정으로만 사용함
    - 호출이 접속할 수 있는 모든 곳: [네트워크와 개인정보](docs/reference-ko.md#네트워크와-개인정보)

---

## 다른 문서

1. **사용**
    - [상세 설명서](docs/reference-ko.md): 도구, 파라미터, 응답, 설정, 한계
    - [변경 기록](CHANGELOG-ko.md): 최근 버전, 0.5.3에서 바뀐 도구 이름, 0.4.x 이후 달라진 점
2. **개발**
    - [개발 안내](docs/development-ko.md): 빌드, 검사, 테스트
    - [소스 구조](ARCHITECTURE-ko.md): 소스 트리
3. **라이선스**
    - Apache-2.0: [LICENSE.md](LICENSE.md)
