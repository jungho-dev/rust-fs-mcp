# 변경 기록

## 최근 변경

1. **0.5.7**
    - 모든 도구 이름이 분야를 나타내는 `fs-`, `git-`, `web-`, `db-`, `os-`로 시작하여 목록에서 같은 종류끼리 모이고, 이름도 짧아짐. 0.5.3~0.5.6의 이름은 없어져 `Unknown tool`로 답하므로 권한 규칙, 차단 목록, 훅 matcher, `defer`에 새 이름을 적어야 함
        1) 파일: `read-whole-files` → `fs-read`, `read-file-lines` → `fs-lines`, `write-file` → `fs-write`, `replace-text-block` → `fs-edit`, `edit-lines-by-number` → `fs-edit-lines`, `replace-pattern-in-files` → `fs-replace`, `compare-two-files` → `fs-diff`
        2) 폴더와 경로: `create-folder` → `fs-mkdir`, `show-folder-tree` → `fs-tree`, `copy-path` → `fs-copy`, `move-path` → `fs-move`, `delete-path-permanently` → `fs-delete`, `get-path-info` → `fs-info`
        3) 검색: `search-file-contents` → `fs-search`, `find-paths-by-attributes` → `fs-find`
        4) git: `show-git-status` → `git-status`, `show-git-diff` → `git-diff`, `show-git-revision` → `git-show`, `stage-git-changes` → `git-add`, `commit-git-staged` → `git-commit`, `amend-git-commit` → `git-amend`
        5) 웹: `search-web` → `web-search`, `fetch-page-text` → `web-fetch`, `convert-html-to-text` → `web-extract`, `download-url-to-file` → `web-download`
        6) DB와 프로세스: `run-sqlite-sql` → `db-sqlite`, `query-mysql-readonly` → `db-mysql`, `run-redis-command` → `db-redis`, `list-processes` → `os-processes`
    - 인자와 결과는 그대로임. 0.5.6 이하 항목은 당시 이름을 유지하며, [0.4.x에서 올라올 때](#04x에서-올라올-때)는 새 이름으로 적음
    - 라이브러리 crate의 공개 처리 함수도 새 이름을 따름. 예: `handle_replace_text_block` → `handle_fs_edit`
    - `web-search`의 `auto`가 Yandex에 먼저 묻고 DuckDuckGo, Seznam, 마지막으로 Google에 물음. 쓰던 Google 웹 전체 검색이 2027-01-01에 끝나기 때문임
    - 검색어의 `OR`를 Yandex에는 같은 뜻의 `|`로 보냄. 전에는 `site:a OR site:b`가 아무것도 찾지 못했음
    - `engine`을 `google`로 지정한 검색이 실패하면 엔진 변경을 권함
    - `fs-read`가 300,000 byte를 넘는 사진성 `png`와 lossless `webp`를 quality 90 `webp` 사본으로 보냄(`lossyFrom`, 항목 줄의 `lossy copy of N bytes`). 글과 UI 이미지는 무손실을 유지하며, `png`는 더 작아질 때 lossless `webp`로 보냄. 디스크의 파일은 바꾸지 않음
2. **0.5.6**
    - `write-file`이 LF로만 온 내용으로 파일을 덮어쓸 때 그 파일의 CRLF 줄바꿈을 유지함. 전에는 파일 전체가 LF로 바뀌었음. CRLF가 들어 있거나 `#!`로 시작하는 내용은 전처럼 보낸 그대로 씀
    - Claude Code 안내서에 Git Bash 함정 두 가지를 추가함. `/`로 시작하는 인자는 모두 경로로 바뀌고, `sed`와 `awk`는 CRLF 파일의 CR을 지움
3. **0.5.5** (crates.io에는 없으며 변경 내용은 0.5.6에 포함됨)
    - `search-file-contents`가 `outputMode`를 받음. `files_with_matches`(`rg -l`), `count`(`rg -c`), `only_matching`(`rg -o`)은 줄 전체 대신 경로, 줄 수, 일치한 부분을 반환함
    - `search-file-contents`가 `invertMatch`(`rg -v`)를 받아 패턴이 없는 줄을 반환함
    - 상세 설명서와 에이전트 안내서를 소스와 현재의 Claude Code, Codex, Copilot, Gemini CLI, OpenCode에 맞췄으며, 2027-01-01에 끝나는 Google 웹 전체 검색도 상세 설명서에 적음
4. **0.5.4**
    - `search-file-contents`가 파일마다 붙이는 제목을 찾은 폴더 아래의 경로(`./src/main.rs`)로 줄이고, 파일 하나를 찾으면 제목을 붙이지 않음. 폴더나 파일의 이름은 항목 줄에 이미 있음
    - 실패한 `search-web`은 바꿔 볼 엔진이 남았을 때만 엔진 변경을 권하고, 연결하지 못한 엔진의 이름을 알림
    - README를 짧은 시작 문서로 줄이고, 자세한 내용은 `docs/reference-ko.md`, `docs/development-ko.md`, `CHANGELOG-ko.md`로 옮김
    - Codex, GitHub Copilot, Gemini CLI, OpenCode 안내서가 0.5.3의 도구 이름을 씀. 이전 버전에서 복사한 안내서에는 없어진 도구 이름이 남아 있음
5. **0.5.3**
    - 모든 도구 이름을 동사로 시작하고 대상을 밝히는 이름으로 바꿈. 옛 이름은 없어져 `Unknown tool`로 답하므로 권한 규칙, 차단 목록, 훅 matcher, `defer`에 새 이름을 적어야 함
        1) 파일: `file-read` → `read-whole-files`, `file-read-line-range` → `read-file-lines`, `file-write` → `write-file`, `file-edit` → `replace-text-block`, `file-edit-lines` → `edit-lines-by-number`, `file-replace` → `replace-pattern-in-files`, `file-diff` → `compare-two-files`
        2) 폴더와 경로: `dir-create` → `create-folder`, `dir-list` → `show-folder-tree`, `path-copy` → `copy-path`, `path-move` → `move-path`, `path-remove` → `delete-path-permanently`, `path-stat` → `get-path-info`
        3) 검색: `fs-search` → `search-file-contents`, `path-find` → `find-paths-by-attributes`
        4) git: `git-status` → `show-git-status`, `git-diff` → `show-git-diff`, `git-show` → `show-git-revision`, `git-add` → `stage-git-changes`, `git-commit` → `commit-git-staged`, `git-amend` → `amend-git-commit`
        5) 웹: `web-search` → `search-web`, `web-fetch` → `fetch-page-text`, `web-extract` → `convert-html-to-text`, `download-to-file` → `download-url-to-file`
        6) DB와 프로세스: `sqlite-query` → `run-sqlite-sql`, `mysql-query` → `query-mysql-readonly`, `redis-command` → `run-redis-command`, `proc-list` → `list-processes`
    - 인자와 결과는 그대로임. 아래 항목은 새 이름으로 적음
    - 라이브러리 crate의 공개 처리 함수도 새 이름을 따름. 예: `handle_file_edit` → `handle_replace_text_block`
    - 읽기, 검색, 쓰기, 폴더 트리 도구의 설명이 한 단계에 필요한 것을 한 호출에 모두 담고, 폴더 목록보다 검색을 먼저 하도록 안내함
6. **0.5.2**
    - 도구 설명에 대신하는 명령, 묶음 호출법, 실패 조건, 더 맞는 이웃 도구를 적고, 이름만으로 뜻을 알기 어려운 매개변수에 설명을 붙임
    - 읽기, 검색, 편집(`replace-pattern-in-files` 제외), 쓰기, `get-path-info` 도구에서 `root`로 한 호출의 상대 경로 전체에 기준 폴더를 한 번만 지정
    - `search-file-contents`가 `beforeLines`, `afterLines`를 받고, 잘린 결과는 전체 매치 줄 중 몇 줄을 보여 줬는지 알림. 이때 `totalCount`는 전체 수이며, 하한값이면 `totalAtLeast: true` 표시
    - 잘린 `find-paths-by-attributes` 결과는 보여 준 항목 수와, 알 수 있으면 전체 일치 수를 알림
    - `get-path-info`는 수정 시각을 본문에 로컬 시간으로 표시. `modified`, `isDirectory`, `isSymlink`, `linkTarget`, `targetError` 필드는 없어졌으므로 이를 읽는 스크립트는 수정 필요
    - 고쳐서 실행하는 인자 실수 추가: `-A`, `-B`, `-C`, 목록 자리에 온 문자열 하나, `run-sqlite-sql`의 `path` 대신 쓴 `database`
    - `create-folder`와 `copy-path`는 더 이상 `anthropic/alwaysLoad`로 표시하지 않음
7. **0.5.1**
    - `fetch-page-text`, `search-web`, `read-whole-files`의 `isUrl`이 `pdftotext`로 PDF 본문을 읽음
    - 손상된 로그처럼 NUL byte가 섞인 텍스트를 바이너리로 거부하지 않고 검색하고 읽음
    - 한 작업 트리에 대한 git 쓰기는 차례로 실행하고, `commit-git-staged`가 git 프로세스를 더 적게 띄움
    - 프로토콜 버전 `2025-11-25` 지원
8. **0.5.0**
    - 0.4.16 다음 버전. 기존 호출에 영향을 주는 변경은 [0.4.x에서 올라올 때](#04x에서-올라올-때) 참고

---

## 0.4.x에서 올라올 때

1. **소스에서 빌드**
    - 빌드에는 Rust 1.98 이상이 필요함. 0.4.16은 1.88로 빌드됨
    - 기본 빌드는 BoringSSL을 컴파일하므로 CMake, LLVM libclang, Git이 필요하고, x86_64 Windows에서는 NASM도 필요함. 자세한 내용은 [소스에서 빌드](docs/development-ko.md#소스에서-빌드) 참고
    - `cargo install rust-fs-mcp --no-default-features`는 가벼운 빌드. 위 도구가 모두 필요 없고 전처럼 C 컴파일러만 있으면 됨
    - 가벼운 빌드에는 Chrome TLS·HTTP/2 에뮬레이션, cookie jar, `br`·`deflate`·`zstd` 압축 해제, `[web]`의 `proxy`·`profile`·`identity_retry`가 없음. 모든 도구와 `web-fetch`의 모든 fallback 단계는 그대로 있음
    - 릴리스 아카이브에는 빌드 도구가 필요 없음
2. **인자**
    - 모든 호출은 실행 전에 도구 스키마로 검사함. 모르는 키, 잘못된 타입, 없는 옵션 값, 빠진 필수 값은 무시하지 않고 `Nothing ran: ...`으로 거부하며, 항목 하나가 틀려도 batch 전체가 실행되지 않음
    - 본문과 그 파일(`content`와 `content_path` 등)을 함께 보내거나, `tail_lines`를 1보다 큰 `start_line`과 함께 쓰면 오류
3. **파일과 편집**
    - `fs-move`는 `force: true`가 없으면 이미 있는 목적지를 거부함. 예전에는 말없이 덮어씀
    - 마지막 줄을 넘는 위치에 `after: true`를 쓴 `fs-edit-lines`는 오류. 예전에는 끝에 덧붙임
    - `mode: "append"`를 쓴 `fs-write`는 글을 파일의 기존 인코딩과 줄바꿈 형식으로 바꿔 쓰며, 그 인코딩으로 표현할 수 없는 문자가 있거나 UTF-8, UTF-16, EUC-KR로 올바르게 읽히지 않는 파일에 ASCII가 아닌 글을 덧붙이면 오류. 예전에는 어떤 파일에든 UTF-8 바이트를 덧붙임
    - 도구가 읽은 뒤 디스크에서 파일이 바뀌었으면 쓰기가 실패함
    - `fs-replace`와 `fs-search`의 `wordMatch`는 `rg -w` 규칙을 따르므로, `--flag`나 `@Autowired`처럼 기호로 시작하거나 끝나는 패턴도 일치함
    - `mode: "ast"`를 쓴 `fs-replace`는 패턴이 잡지 않은 치환 변수를 거부함. 예전에는 그 자리를 빈 글로 씀
    - `fs-diff`는 NUL 바이트가 든 글을 UTF-16이 아니면 거부함. 예전에는 디코딩할 수 없는 글만 거부함
    - `fs-tree`는 링크도 `name@`으로 나열함. 예전에는 링크를 뺌
4. **검색**
    - 줄바꿈(`\n`)이 꼭 필요한 `fs-search` 패턴에는 `multiline: true`가 있어야 하며, 없으면 0건이 아니라 오류
    - `maxResults`는 문맥 줄을 빼고 매치만 세며, 남는 매치는 경로순으로 앞선 것
    - `fs-search`의 `maxResults: 0`은 오류. 예전에는 빈 결과를 반환함
5. **Git**
    - `paths`, `filesToStage`, `filePath`는 저장소 루트가 아니라 넘긴 `path` 기준으로 읽으며, 루트 기준으로만 있는 이름은 거부함
    - `staged: true`를 쓴 `git-diff`는 revision을 하나만 받으며, 두 개나 범위를 주면 오류
    - `paths: []`를 쓴 `git-add`는 오류. 예전에는 `path` 아래 전부를 stage했으며, `paths` 없이 부르면 지금도 그렇게 동작함
    - `git-add`, `git-commit`, `git-amend`는 `core.worktree`나 `GIT_WORK_TREE`가 다른 곳을 가리키는 저장소를 거부함
6. **웹**
    - `web-search`에는 `page` 옵션과 `bing` 엔진이 없음. `engine`은 `auto`, `google`, `duckduckgo`, `yandex`, `seznam` 중 하나
    - `web-fetch`는 PDF가 아닌 바이너리 본문과 읽을 내용이 없는 페이지를 오류로 돌려주고, `isUrl`을 쓴 `fs-read`는 2xx가 아닌 상태와 봇 챌린지도 오류로 돌려줌. 예전에는 내용으로 돌려줌
    - 로그인 페이지로 가는 redirect는 이제 성공으로 치지 않음: `web-fetch`는 fallback 단계를 시작하고, `fetchTop`, `web-download`, `isUrl`을 쓴 `fs-read`는 오류를 돌려줌
    - 사이트가 거부하면 `web-fetch`는 두 번째 클라이언트로 한 번 더 요청한 뒤 Wayback Machine에 묻고, `fallback: false`가 이 단계를 모두 끔. 설치된 브라우저는 `[web]`에 `browser = true`가 있을 때만 이 단계에 들어감
    - `web-download`는 봇 챌린지나 로그인 페이지가 아닌 2xx 응답을 비어 있지 않은 본문까지 온전히 받았을 때만 쓰며, 오류 페이지나 빈 다운로드는 거부함
    - 공개 페이지가 loopback으로 요청을 redirect할 수 없음
7. **데이터베이스**
    - `db-mysql`은 시퀀스 변경, 더 많은 복제 대기 함수, 서버 상태를 바꾸는 플러그인 함수, 따옴표 밖 제어 문자도 거부함
    - `db-sqlite`는 서버 프로세스 전체를 바꾸는 `PRAGMA`에 값을 주면 거부함
    - `db-redis`는 `SAVE`, `SWAPDB`, `CLIENT PAUSE`, `CLIENT UNPAUSE`, `ACL LOG RESET`, ACL 사용자 변경도 거부함
8. **프로토콜과 결과**
    - JSON-RPC 배열은 클라이언트가 `2025-03-26`으로 협상했을 때만 배열로 응답함
    - 쓰기 도구의 성공 항목은 짧은 한 줄로 돌아오고 lossless 모드에서는 `[meta]` 필드가 없으므로, 그 줄을 파싱하는 스크립트는 고쳐야 함
    - `os-processes`의 텍스트는 헤더 줄 위에 `200 of 340 processes` 같은 개수 줄로 시작함
    - `tools/list`는 `args_path`, `content_offset`처럼 드물게 쓰는 키를 싣지 않으며, 그 키를 보내는 호출은 전과 같이 동작함
