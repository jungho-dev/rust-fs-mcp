# Architecture

## 소스 트리

```markdown
rust-fs-mcp/
├── src/
│   ├── main.rs : 실행 진입점, stdio 서버 또는 --isolated-worker 프로세스 실행
│   ├── lib.rs : core, protocol, tools 모듈 공개 경로
│   ├── protocol/
│   │   ├── mod.rs : protocol 모듈 묶음, protocol::server 재노출
│   │   ├── jsonrpc/
│   │   │   ├── mod.rs : JSON-RPC 전송 묶음
│   │   │   ├── server.rs : JSON-RPC 줄 단위 루프, 버전 협상, ping, 대기열에 상한을 둔 tools/call 동시 처리, panic을 일으킨 도구의 오류 응답, notifications/cancelled, stdin이 닫힌 뒤 종료
│   │   │   ├── panic_tests.rs : panic을 일으킨 도구의 오류 응답, 서버 계속 실행, release 프로필의 unwind 테스트
│   │   │   └── stdio_tests.rs : stdin이 닫힌 뒤 종료, 배열 호출, 큰 줄의 메모리 테스트
│   │   └── catalog/
│   │       ├── mod.rs : 도구 catalog 묶음
│   │       └── tools.rs : 도구 이름, title, 도구별 설명, 이름만으로 뜻을 알 수 없는 매개변수에 설명을 붙인 입력 스키마, 드물게 쓰는 키를 뺀 공개 스키마, annotation, [tools] defer를 뺀 항상 로드 집합, list-processes는 Windows에서만, run-sqlite-sql은 항상, query-mysql-readonly와 run-redis-command는 설정 시에만 노출
│   ├── tools/
│   │   ├── mod.rs : 도구 이름 분기, 기존 모듈 경로 alias
│   │   ├── args/
│   │   │   ├── mod.rs : 인자 도메인 묶음
│   │   │   ├── arg_shape.rs : 분기 전 모든 호출의 인자 형태 보정과 스키마 검사
│   │   │   ├── arg_check.rs : 입력 스키마 기준 필드 검사, 가장 비슷한 키 안내, 값 변환
│   │   │   ├── dispatch_tests.rs : 모든 catalog 도구의 잘못된 키·타입·형태 테스트
│   │   │   └── common.rs : 도메인 공통 인자 읽기, 경로 규칙
│   │   ├── fs/
│   │   │   ├── mod.rs : fs 도메인 묶음, 핸들러 교차 테스트
│   │   │   ├── read.rs : read-whole-files, 인코딩, 이미지(convert.rs로 변환·축소), PDF 텍스트, isUrl 읽기
│   │   │   ├── lines.rs : read-file-lines
│   │   │   ├── write.rs : write-file, 링크·권한·속성·CRLF 줄바꿈을 유지하는 원자적 쓰기, 디스크 변경 검사
│   │   │   ├── dir.rs : create-folder, show-folder-tree, 링크는 표시만 하고 들어가지 않음, 제외 패턴
│   │   │   ├── path_ops.rs : copy-path, 읽기 전용 항목을 유지하는 볼륨 간 단계적 이동을 포함한 move-path, delete-path-permanently, get-path-info
│   │   │   ├── edit.rs : replace-text-block, edit-lines-by-number, dryRun 미리보기
│   │   │   ├── edit_hint.rs : old_string을 못 찾았을 때 가장 가까운 텍스트와 재시도 방법 안내
│   │   │   ├── replace.rs : replace-pattern-in-files, sd 방식 regex·literal·ast 치환, 전체 성공 시에만 쓰기, 대형 파일 diff용 편집 스팬
│   │   │   ├── compare.rs : compare-two-files, git 없는 unified diff
│   │   │   ├── convert.rs : pdftotext로 PDF 텍스트, magick으로 웹 밖 이미지를 WebP로 변환, 셸 없이 실행
│   │   │   └── shared.rs : 항목 읽기, 변경 경로 추출, 서버 간에도 통하는 실제 파일별 쓰기 잠금
│   │   ├── search/
│   │   │   ├── mod.rs : search-file-contents 핸들러, 엔진 선택, 출력 방식, 방식별 단위의 totalCount, 검색하지 않은 대상 안내
│   │   │   ├── matcher.rs : regex, fancy-regex 매처, smart-case
│   │   │   ├── walk.rs : 경로순 병렬 탐색, 줄·파일 이름·개수·일치 부분을 모으는 grep sink, 예산, 잘린 뒤까지 세기, 건너뛴 대상 기록
│   │   │   ├── find.rs : find-paths-by-attributes, fd 방식 이름·타입·크기·시간 필터, pattern의 glob 해석, 0건일 때 건너뛴 항목 다시 확인
│   │   │   ├── passed.rs : find-paths-by-attributes 탐색 필터, 건너뛴 숨김·기본 제외 항목 기록
│   │   │   ├── ast.rs : ast-grep CLI 기반 replace-pattern-in-files mode "ast" 용 재작성 편집, 확장자와 무관한 lang
│   │   │   └── tests.rs : search-file-contents 종단 테스트
│   │   ├── git/
│   │   │   ├── mod.rs : git 도메인 묶음
│   │   │   ├── repo.rs : git CLI 실행, 조상 탐색 toplevel 해석과 rev-parse 폴백, 분리된 작업 트리는 읽기 전용
│   │   │   ├── scope.rs : 요청 폴더 기준 이름 해석, pathspec, 한 작업 트리를 바꾸는 호출의 순번
│   │   │   ├── snapshot.rs : git 실행 없이 git 폴더에서 읽는 index 목록과 HEAD 커밋, 그 밖의 형태는 git에 물음
│   │   │   ├── worktree.rs : show-git-status, stage-git-changes
│   │   │   ├── commit.rs : commit-git-staged, amend-git-commit, 메시지 검사, BOM을 뺀 messagePath
│   │   │   ├── content.rs : 파일 내용이 든 git 출력, 파일별 UTF-8 또는 EUC-KR/CP949 디코딩
│   │   │   └── inspect.rs : show-git-diff, show-git-revision
│   │   ├── web/
│   │   │   ├── mod.rs : web 도메인 묶음, 공통 필드 읽기
│   │   │   ├── search.rs : search-web, 엔진 선택, fetchTop 페이지 읽기
│   │   │   ├── fetch.rs : fetch-page-text, fallback과 페이지 완성, 거의 빈 페이지의 안내, offset용 텍스트 캐시
│   │   │   ├── pdf.rs : 가져온 PDF의 텍스트를 pdftotext로 읽음, 끝나면 지우는 임시 파일, search-web과 read-whole-files도 함께 씀, 강제 종료된 서버가 남긴 파일 삭제
│   │   │   ├── extract.rs : convert-html-to-text
│   │   │   └── download.rs : download-url-to-file, 강제 종료된 서버가 남긴 임시 파일 삭제
│   │   ├── sys/
│   │   │   ├── mod.rs : 시스템 도구 도메인 묶음
│   │   │   └── proc.rs : list-processes, wtsapi32로 프로세스 내에서 읽는 프로세스 표, 이름·PID 필터, 나열한 수와 일치한 수를 적은 첫 줄, Windows 전용
│   │   ├── sql/
│   │   │   ├── mod.rs : sql 도메인 묶음
│   │   │   ├── query.rs : query-mysql-readonly 핸들러, 설정값 이내로 제한하는 행 수·시간 상한
│   │   │   ├── gate.rs : 읽기 전용 문장 게이트, 대기·잠금·서버 상태 변경 함수 차단
│   │   │   ├── session.rs : 캐시된 연결 1개, READ ONLY 트랜잭션, 호출당 마감 하나, 시간 초과·취소 시 KILL QUERY
│   │   │   └── render.rs : 결과 행 JSON 객체 렌더링
│   │   ├── sqlite/
│   │   │   ├── mod.rs : sqlite 도메인 묶음
│   │   │   ├── query.rs : 내장 SQLite(rusqlite, C로 컴파일) 기반 run-sqlite-sql 핸들러, 호출당 연결, 시간 제한·취소용 interrupt 감시, 선택적 트랜잭션 감싸기, 행 수·시간 상한
│   │   │   ├── guard.rs : 마감·취소 시 끝나는 잠금 대기, 읽기 전용 VACUUM과 프로세스 전역 PRAGMA 값 거부
│   │   │   ├── params.rs : params, namedParams 바인딩
│   │   │   └── render.rs : 결과 행 JSON 객체 렌더링, BLOB은 hex
│   │   └── redis/
│   │       ├── mod.rs : redis 도메인 묶음
│   │       ├── command.rs : run-redis-command 핸들러, config.toml 대상만, 대상 설정값 이내로 제한하는 상한
│   │       ├── gate.rs : 서버 탈출·관리 변경, 스트리밍, 연결 상태, Lua 스크립팅, 차단 대기, MULTI 짝을 검사하는 명령 게이트
│   │       ├── session.rs : 직렬 실행, 대상별 유휴 연결 1개, 재사용 전 PING, 유휴 정리 스레드
│   │       └── render.rs : 명령별 JSON 한 줄 응답 렌더링
│   └── core/
│       ├── mod.rs : core 모듈 묶음, core::<name> 평면 경로 재노출
│       ├── call/
│       │   ├── mod.rs : 도구 호출 공통 처리 묶음
│       │   ├── args_ref.rs : args_path 인자 파일 처리
│       │   ├── batch.rs : batch 실행기, worker pool, batch 결과 형식
│       │   ├── budget.rs : 데이터베이스 대기용 마감 시각과 취소 플래그
│       │   ├── budget/
│       │   │   ├── loopback.rs : 테스트 전용 가짜 서버 연결 수락, 클라이언트가 연결하지 않거나 조용해지면 스스로 종료
│       │   │   └── stopwatch.rs : 테스트 전용 제시간 종료 검사 시계, 바쁜 PC의 지연만큼 제한을 늘림
│       │   ├── cancel.rs : tools/call 취소 등록부, 스레드별 취소 범위
│       │   └── response.rs : RawResult, 응답 envelope, 호스트별 출력 예산
│       ├── config/
│       │   ├── mod.rs : 설정 묶음
│       │   ├── paths.rs : 홈 경로 확장, 경로 정규화
│       │   ├── nearby.rs : 없는 경로에 가장 가까운 폴더와 비슷한 이름 안내, 모든 파일·검색·git 도구 공용
│       │   ├── settings.rs : config.toml 로더([output], [web], [tools], [mysql], [redis])
│       │   ├── redis.rs : [redis], [redis.<name>] 대상, 키 기본값, 이름 규칙
│       │   └── client.rs : MCP 호스트 판별, 호스트별 결과 정책
│       ├── process/
│       │   ├── mod.rs : 자식 프로세스 묶음
│       │   ├── external.rs : 시간 제한과 취소를 적용한 git, ast-grep, pdftotext, magick 실행, 실행 파일 해석, 원시 바이트 출력
│       │   ├── tree.rs : 외부 도구 하나와 그 도구가 시작한 모든 프로세스, Windows는 Job Object, 그 밖은 process group, 잠금 파일을 남기지 않는 git 중단
│       │   └── isolate.rs : fancy-regex 작업용 kill 가능 워커 프로세스, 대기 워커 1개, 서버가 강제 종료되면 도구를 끝내는 감시 프로세스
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
│       │   └── encoding.rs : UTF-16, EUC-KR/CP949 디코딩과 재인코딩, NUL 바이트가 섞인 텍스트와 바이너리 구분
│       └── web/
│           ├── mod.rs : 웹 계층 묶음
│           ├── browser.rs : 설치된 Chromium 계열 브라우저를 빈 프로필로 잠깐 띄우는 headless 실행
│           ├── challenge.rs : 봇 챌린지, CAPTCHA 페이지, JavaScript 검사, redirect가 이끈 로그인 페이지 판정
│           ├── devtools.rs : loopback WebSocket 하나를 쓰는 작은 Chrome DevTools Protocol 클라이언트
│           ├── dial.rs : 직접 보내는 모든 요청 앞의 TCP 연결 단계, 짧은 제한 안의 주소 경주, 연결을 두 번 버린 호스트를 5분 동안 기억
│           ├── fallback.rs : 거부당했거나 스크립트뿐인 페이지의 단계별 처리, 두 번째 클라이언트 신원, [web] browser를 켰을 때 설치된 브라우저, Wayback Machine snapshot
│           ├── gate.rs : 띄운 브라우저에 SSRF 검사를 적용하는 loopback 필터 proxy
│           ├── host_memory.rs : 호스트별 성공한 단계와 페이지별 거부를 5분 동안 기억
│           ├── http.rs : HTTP 클라이언트, SSRF guard, RFC 3986 URL 해석
│           ├── profile.rs : Chrome 148/149 프로파일(에뮬레이션, Windows 헤더 집합, 사용자 지정 User-Agent 매칭, CR/LF/NUL 거부)
│           ├── wreq_transport.rs : 기본 wreq 전송(브라우저 에뮬레이션, 정합 헤더, cookie jar, 응답 압축 해제, 스트리밍 본문 상한, proxy, identity retry, 정리된 오류)
│           ├── search/
│           │   ├── mod.rs : 엔진 순서, 시간 배분, 거부하거나 연결할 수 없는 엔진의 휴지
│           │   ├── google.rs : Google Programmable Search element 클라이언트
│           │   ├── duckduckgo.rs : form POST로 읽는 DuckDuckGo HTML 페이지
│           │   ├── yandex.rs : 웹 전체 모드의 Yandex 사이트 검색 페이지, 다음으로 메인 검색 페이지
│           │   └── seznam.rs : Seznam 결과 페이지
│           ├── html.rs : text·markdown·links·readability 변환
│           ├── dom.rs : HTML 트리 빌더, 나중에 온 template 조각을 제자리로 이동
│           └── entities.rs : HTML 문자 참조
├── tests/
│   ├── tool_matrix.rs : 항상 노출되는 catalog 도구 전부를 dispatch로 호출
│   ├── isolation.rs : 실제 바이너리 기준 fancy-regex 폭주 kill·워커 크래시 검증
│   ├── process_cleanup.rs : 호출 취소, stdin 종료, 서버 강제 종료 뒤 프로세스와 git 잠금 파일이 남지 않는지 검증
│   ├── web_runtime.rs : loopback 서버 상대로 실제 바이너리의 웹 도구, 프로파일 헤더, SSRF 거부, 읽을 수 없는 페이지와 로그인 페이지, 실패한 다운로드 검증
│   ├── sqlite_query.rs : 실제 데이터베이스 파일로 run-sqlite-sql, 트랜잭션, 잠금 대기, 취소, 읽기 전용, 행 상한 검증
│   ├── performance.rs : 기본 제외된 로컬 시간 측정
│   ├── support/disk_watch.rs : stopwatch.rs의 디스크판, 디스크가 파일 작업을 붙잡은 시간 측정
│   └── fixtures/web-search/ : 파서 테스트용으로 저장한 Yandex, Seznam 결과 페이지
├── bench/
│   └── results/ : 벤치마크 결과 스냅샷
├── docs/
│   ├── claude/FS.md : Claude Code 라우팅 가이드
│   ├── codex/FS.md : Codex 라우팅 가이드
│   ├── copilot/FS.md : GitHub Copilot 라우팅 가이드
│   ├── gemini/FS.md : Gemini CLI 라우팅 가이드
│   ├── opencode/FS.md : OpenCode 라우팅 가이드
│   ├── reference-ko.md : 도구, 파라미터, 응답, 설정, 네트워크 사용, 한계(영어: reference.md)
│   ├── development-ko.md : 빌드, 검사, 테스트(영어: development.md)
│   └── config.example.toml : 모든 키에 설명을 단 config.toml 예시
├── .github/workflows/
│   ├── ci.yml : 타깃별 fmt, clippy, build, test, no-default-features 검사, MSRV 1.98 검사
│   └── release.yml : 타깃별 릴리스 아카이브와 체크섬
├── .cargo/config.toml : vendor 소스 치환, 로컬 링커, 빌드 환경(libclang, CMake/Ninja, C++ 런타임), 테스트 환경 격리
├── .cmd/
│   ├── build.cmd : Windows 릴리스 배포, staging에서 빌드·Authenticode 서명 후 실행 파일 교체
│   ├── publish.cmd : crates.io 배포
│   ├── fp-report.cmd : fp-report.ps1 실행기
│   ├── fp-report.ps1 : 릴리스 exe의 백신 오탐 신고용 증거 묶음 생성
│   └── sign.ps1 : 릴리스 exe 서명 (사내 또는 로컬 인증서)
├── assets/icon/ : 앱 아이콘 (rust-fs-mcp.webp·-small.webp 원본, build_icon.py, 생성된 rust-fs-mcp.ico)
├── build.rs : Windows 아이콘·VERSIONINFO·manifest 삽입, gnullvm 타깃의 C++ 런타임 정적 링크로 추가 DLL 불필요
├── Cargo.toml : 패키지 메타데이터, 의존성, 기능(기본 web-wreq: stream 기능을 켠 wreq, wreq-util, tokio, futures-util), panic 때 unwind하는 release 프로필
├── README-ko.md : 짧은 시작 문서(영어: README.md)
├── CHANGELOG-ko.md : 최근 버전과 0.4.x 이후 변경(영어: CHANGELOG.md)
├── ARCHITECTURE-ko.md : 소스 트리(영어: ARCHITECTURE.md)
└── LICENSE.md : Apache-2.0
```
