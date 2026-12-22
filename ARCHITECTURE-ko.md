# Architecture

## 소스 트리

```markdown
rust-fs-mcp/
├── src/
│   ├── main.rs : 실행 진입점, stdio 서버 또는 --isolated-worker 작업 실행
│   ├── lib.rs : core, protocol, tools 모듈 공개 경로
│   ├── protocol/
│   │   ├── mod.rs : protocol 모듈 묶음, protocol::server 재노출
│   │   ├── jsonrpc/
│   │   │   ├── mod.rs : JSON-RPC 전송 묶음
│   │   │   └── server.rs : JSON-RPC 줄 단위 루프, 버전 협상, ping, tools/call 동시 처리, notifications/cancelled
│   │   └── catalog/
│   │       ├── mod.rs : 도구 catalog 묶음
│   │       └── tools.rs : 도구 이름, title, 입력 스키마, annotation, 항상 로드 집합, proc-list는 Windows에서만, sqlite-query는 항상, mysql-query와 redis-command는 설정 시에만 노출
│   ├── tools/
│   │   ├── mod.rs : 도구 이름 분기, 기존 모듈 경로 alias
│   │   ├── args/
│   │   │   ├── mod.rs : 인자 도메인 묶음
│   │   │   ├── arg_shape.rs : 분기 전 인자 형태 보정
│   │   │   └── common.rs : 도메인 공통 인자 읽기, 경로 규칙
│   │   ├── fs/
│   │   │   ├── mod.rs : fs 도메인 묶음, 핸들러 교차 테스트
│   │   │   ├── read.rs : file-read, 인코딩, 이미지(convert.rs로 변환·축소), PDF 텍스트, isUrl 읽기
│   │   │   ├── lines.rs : file-read-line-range
│   │   │   ├── write.rs : file-write, 임시 파일 원자적 쓰기
│   │   │   ├── dir.rs : dir-create, dir-list, 제외 패턴
│   │   │   ├── path_ops.rs : path-copy, path-move, path-remove, path-stat
│   │   │   ├── edit.rs : file-edit, file-edit-lines, dryRun 미리보기
│   │   │   ├── replace.rs : file-replace, sd 방식 regex·literal·ast 치환, 전체 성공 시에만 쓰기, 대형 파일 diff용 편집 스팬
│   │   │   ├── compare.rs : file-diff, git 없는 unified diff
│   │   │   ├── convert.rs : pdftotext로 PDF 텍스트, magick으로 웹 밖 이미지를 WebP로 변환, 셸 없이 실행
│   │   │   └── shared.rs : 항목 읽기, 변경 경로 추출, 경로별 쓰기 잠금
│   │   ├── search/
│   │   │   ├── mod.rs : fs-search 핸들러, 엔진 선택, 매치 줄 totalCount
│   │   │   ├── matcher.rs : regex, fancy-regex 매처, smart-case
│   │   │   ├── walk.rs : 병렬 탐색, grep sink, 예산, 매치 줄 세기
│   │   │   ├── find.rs : path-find, fd 방식 이름·타입·크기·시간 필터
│   │   │   ├── ast.rs : ast-grep CLI 기반 file-replace mode "ast" 용 재작성 편집
│   │   │   └── tests.rs : fs-search 종단 테스트
│   │   ├── git/
│   │   │   ├── mod.rs : git 도메인 묶음
│   │   │   ├── repo.rs : git CLI 실행, 조상 탐색 toplevel 해석과 캐시
│   │   │   ├── worktree.rs : git-status, git-add
│   │   │   ├── commit.rs : git-commit, git-amend, 메시지 검사
│   │   │   └── inspect.rs : git-diff, git-show
│   │   ├── web/
│   │   │   ├── mod.rs : web 도메인 묶음, 공통 필드 읽기
│   │   │   ├── search.rs : web-search
│   │   │   ├── fetch.rs : web-fetch
│   │   │   ├── extract.rs : web-extract
│   │   │   └── download.rs : download-to-file
│   │   ├── sys/
│   │   │   ├── mod.rs : 시스템 도구 도메인 묶음
│   │   │   └── proc.rs : proc-list, 고정 System32 tasklist.exe, 이름·PID 필터, Windows 전용
│   │   ├── sql/
│   │   │   ├── mod.rs : sql 도메인 묶음
│   │   │   ├── query.rs : mysql-query 핸들러, 설정값 이내로 제한하는 행 수·시간 상한
│   │   │   ├── gate.rs : 읽기 전용 문장 게이트
│   │   │   ├── session.rs : 캐시된 연결 1개, READ ONLY 트랜잭션, 시간 제한, 시간 초과 시 KILL QUERY
│   │   │   └── render.rs : 결과 행 JSON 객체 렌더링
│   │   ├── sqlite/
│   │   │   ├── mod.rs : sqlite 도메인 묶음
│   │   │   ├── query.rs : 내장 SQLite(rusqlite, C로 컴파일) 기반 sqlite-query 핸들러, 호출당 연결, 시간 제한·취소용 interrupt 감시, 선택적 트랜잭션 감싸기, 행 수·시간 상한
│   │   │   ├── params.rs : params, namedParams 바인딩
│   │   │   └── render.rs : 결과 행 JSON 객체 렌더링, BLOB은 hex
│   │   └── redis/
│   │       ├── mod.rs : redis 도메인 묶음
│   │       ├── command.rs : redis-command 핸들러, config.toml 대상만, 대상 설정값 이내로 제한하는 상한
│   │       ├── gate.rs : 서버 탈출·관리 변경, 스트리밍, 연결 상태, Lua 스크립팅, 차단 대기, MULTI 짝을 검사하는 명령 게이트
│   │       ├── session.rs : 직렬 실행, 대상별 유휴 연결 1개, 재사용 전 PING, 유휴 정리 스레드
│   │       └── render.rs : 명령별 JSON 한 줄 응답 렌더링
│   └── core/
│       ├── mod.rs : core 모듈 묶음, core::<name> 평면 경로 재노출
│       ├── call/
│       │   ├── mod.rs : 도구 호출 공통 처리 묶음
│       │   ├── args_ref.rs : args_path 인자 파일 처리
│       │   ├── batch.rs : batch 실행기, worker pool, batch 결과 형식
│       │   ├── cancel.rs : tools/call 취소 등록부, 스레드별 취소 범위
│       │   └── response.rs : RawResult, 응답 envelope, 호스트별 출력 예산
│       ├── config/
│       │   ├── mod.rs : 설정 묶음
│       │   ├── paths.rs : 홈 경로 확장, 경로 정규화
│       │   ├── settings.rs : config.toml 로더([output], [web], [mysql], [redis])
│       │   ├── redis.rs : [redis], [redis.<name>] 대상, 키 기본값, 이름 규칙
│       │   └── client.rs : MCP 호스트 판별, 호스트별 결과 정책
│       ├── process/
│       │   ├── mod.rs : 자식 프로세스 묶음
│       │   ├── external.rs : 시간 제한을 둔 git, ast-grep, tasklist, pdftotext, magick 실행, 실행 파일 해석, 원시 바이트 출력
│       │   └── isolate.rs : fancy-regex 작업용 kill 가능 워커 프로세스, 대기 워커 1개
│       ├── redis/
│       │   ├── mod.rs : RESP2 클라이언트 묶음
│       │   ├── connection.rs : 평문 TCP 연결, AUTH, SELECT, 왕복당 명령 1개, redirect는 반환만
│       │   ├── resp.rs : RESP2 프레이밍, argv 인코딩, 상한 있는 응답 파서
│       │   └── fake_server.rs : 테스트 전용 loopback Redis 서버
│       ├── sql/
│       │   ├── mod.rs : MySQL wire 클라이언트 묶음
│       │   ├── password.rs : 환경 변수, DPAPI 봉인 파일, 설정값에서 비밀번호 해석
│       │   ├── types.rs : 연결 옵션, 행 상한, 결과 집합, 문장 요약
│       │   ├── error.rs : 클라이언트 오류 타입, 시간 초과 표시
│       │   ├── connection.rs : 평문 TCP 연결, I/O 시간 제한, 종료
│       │   ├── handshake.rs : handshake, mysql_native_password·caching_sha2_password 인증
│       │   ├── statement.rs : COM_QUERY 실행, 행 상한 내 결과 집합 읽기
│       │   ├── packet.rs : 패킷 프레이밍, payload 읽기
│       │   ├── digest.rs : 인증 scramble용 SHA-1, SHA-256
│       │   ├── rsa.rs : 서버 공개 키 RSA-OAEP 암호화
│       │   ├── random.rs : RSA-OAEP seed용 OS 난수
│       │   └── fake_server.rs : 테스트 전용 loopback MySQL 서버
│       ├── text/
│       │   ├── mod.rs : 텍스트 계층 묶음
│       │   ├── diff.rs : 공용 unified diff 엔진(similar), CRLF 정규화, 대형 replace 미리보기용 스팬 diff
│       │   └── encoding.rs : UTF-16, EUC-KR/CP949 디코딩과 재인코딩
│       └── web/
│           ├── mod.rs : 웹 계층 묶음
│           ├── challenge.rs : 응답 헤더·챌린지 본문 기반 봇 차단 판정
│           ├── fallback.rs : 차단된 페이지의 Wayback Machine snapshot fallback
│           ├── http.rs : HTTP 클라이언트, SSRF guard, RFC 3986 URL 해석
│           ├── profile.rs : Chrome 148/149 프로파일(에뮬레이션, Windows 헤더 집합, 사용자 지정 User-Agent 매칭, CR/LF/NUL 거부)
│           ├── wreq_transport.rs : 기본 wreq 전송(브라우저 에뮬레이션, 정합 헤더, cookie jar, 응답 압축 해제, 스트리밍 본문 상한, proxy, identity retry, 정리된 오류)
│           ├── search.rs : web-search 백엔드(Bing HTML 우선, DuckDuckGo HTML fallback, 요청 시 Google CSE), 공유 데드라인 예산
│           ├── search/
│           │   └── bing.rs : 페이지 offset을 쓰는 Bing HTML SERP 클라이언트, 의존성 없는 `li.b_algo` 파서와 `ck/a` redirect 해석
│           └── html.rs : HTML 트리 빌더, text·markdown·links·readability 변환
├── tests/
│   ├── tool_matrix.rs : catalog의 모든 도구를 dispatch로 호출
│   ├── isolation.rs : 실제 바이너리 기준 fancy-regex 폭주 kill·워커 크래시 검증
│   └── performance.rs : 기본 제외된 로컬 시간 측정
├── bench/
│   └── results/ : 벤치마크 결과 스냅샷
├── docs/
│   ├── claude/FS.md : Claude Code 라우팅 가이드
│   ├── codex/FS.md : Codex 라우팅 가이드
│   ├── copilot/FS.md : GitHub Copilot 라우팅 가이드
│   ├── gemini/FS.md : Gemini CLI 라우팅 가이드
│   └── opencode/FS.md : OpenCode 라우팅 가이드
├── .github/workflows/
│   ├── ci.yml : 타깃별 fmt, clippy, build, test, no-default-features 검사, MSRV 1.98 검사
│   └── release.yml : 타깃별 릴리스 아카이브와 체크섬
├── .cargo/config.toml : vendor 소스 치환, 로컬 링커, 빌드 환경(libclang, CMake/Ninja, C++ 런타임), 테스트 환경 격리
├── .cmd/
│   ├── build.cmd : Windows 릴리스 배포, Authenticode 서명
│   ├── publish.cmd : crates.io 배포
│   └── sign.ps1 : 릴리스 exe 서명 (사내 또는 로컬 인증서)
├── assets/icon/ : 앱 아이콘 (rust-fs-mcp.webp·-small.webp 원본, build_icon.py, 생성된 rust-fs-mcp.ico)
├── build.rs : Windows 아이콘·VERSIONINFO·manifest 삽입, gnullvm 타깃용 libunwind.dll 복사
├── Cargo.toml : 패키지 메타데이터, 의존성, 기능(기본 web-wreq: stream 기능을 켠 wreq, wreq-util, tokio, futures-util)
├── README-ko.md : 사용 안내
└── LICENSE.md : Apache-2.0
```
