//! external.rs
//! core::process::external
//!
//! Wrapper that spawns external CLIs (git, ast-grep, pdftotext, magick) resolved from PATH and collects stdout / stderr.
//! Uses reader threads and an mpsc channel to handle EOF, exit, timeout, and cancellation in a single loop.
//! A collected run ends when the tool itself has exited and its pipes are drained, so a background child that keeps them open does not delay it.
//! ast-grep resolves to an absolute path (RUST_FS_MCP_AST_GREP, the server folder on Windows, PATH, or an npm @ast-grep/cli install) and streams stdout by line.
//! Every run is a ProcessTree (core::process::tree): a timeout, a cancelled call, or the end of the server also stops the processes the tool launched.
//! run_git_change marks a git command that writes to the repository, which is stopped without leaving lock files.
//! On Windows children share the server console when one is attached (no console host per child) and get CREATE_NO_WINDOW otherwise; git runs with terminal prompts disabled.
//!

use super::tree::{GitChange, ProcessTree};
use crate::core::call::budget::{BudgetEnd, CallBudget};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalTool {
    Git,
    AstGrep,
    PdfToText,
    Magick,
}
impl ExternalTool {
    // Command name resolved from PATH. The system PATH binary is invoked directly.
    fn command_name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::AstGrep => "ast-grep",
            Self::PdfToText => "pdftotext",
            Self::Magick => "magick",
        }
    }
    pub fn backend_name(self) -> &'static str {
        match self {
            Self::Git => "path-git",
            Self::AstGrep => "path-ast-grep",
            Self::PdfToText => "path-pdftotext",
            Self::Magick => "path-magick",
        }
    }
    // External tools are resolved from PATH. git caches a de-shuttled path, ast-grep its resolved binary.
    fn resolve_command(self) -> Result<OsString, String> {
        match self {
            Self::Git => git_command().map(OsString::from),
            Self::AstGrep => ast_grep_program().map(|program| program.as_os_str().to_owned()),
            Self::PdfToText => find_converter(PDFTOTEXT_ENV, "pdftotext"),
            Self::Magick => find_converter(MAGICK_ENV, "magick"),
        }
    }
}
// git.exe 해석 캐시: Git-for-Windows의 cmd\git.exe는 mingw64\bin\git.exe를 다시 실행하는
// 셔틀이라 호출당 ~13ms를 더 쓴다(실측 77ms vs 64ms). PATH에서 찾은 경로가 셔틀이면
// 실제 바이너리로 1회 치환해 캐시한다. 상대 PATH 항목은 저장소 cwd 기준 실행이 되므로 제외한다.
static GIT_COMMAND: OnceLock<Option<String>> = OnceLock::new();
fn git_command() -> Result<&'static str, String> {
    GIT_COMMAND
        .get_or_init(resolve_git)
        .as_deref()
        .ok_or_else(|| {
            "Failed to start path-git: git was not found in any absolute PATH directory. Ensure 'git' is installed and on PATH.".to_string()
        })
}
fn resolve_git() -> Option<String> {
    let found = find_on_path("git")?;
    // Windows 설치 폴더의 cmd, bin 셔틀 (중단 대상 pid 도 git 자신이 됨)
    let launcher_root = found
        .parent()
        .filter(|folder| cfg!(windows) && (folder.ends_with("cmd") || folder.ends_with("bin")))
        .and_then(Path::parent);
    let direct = launcher_root.and_then(|root| {
        ["mingw64", "ucrt64", "clangarm64"]
            .iter()
            .map(|system| root.join(system).join("bin").join("git.exe"))
            .find(|candidate| candidate.is_file())
    });
    Some(direct.unwrap_or(found).to_string_lossy().into_owned())
}
// PATH 절대 경로 항목만 탐색 (빈·상대 항목 제외)
fn find_on_path(name: &str) -> Option<PathBuf> {
    find_in_dirs(&std::env::var_os("PATH")?, name)
}
fn find_in_dirs(paths: &OsStr, name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    for dir in std::env::split_paths(paths) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(&file);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
// pdftotext, magick 실행 파일 지정 환경변수
const PDFTOTEXT_ENV: &str = "RUST_FS_MCP_PDFTOTEXT";
const MAGICK_ENV: &str = "RUST_FS_MCP_MAGICK";
// 환경변수 절대 경로, PATH 절대 경로 항목 순
fn find_converter(env_name: &str, name: &str) -> Result<OsString, String> {
    let explicit = std::env::var_os(env_name)
        .map(PathBuf::from)
        .filter(|program| program.is_absolute() && program.is_file());
    explicit
        .or_else(|| find_on_path(name))
        .map(PathBuf::into_os_string)
        .ok_or_else(|| {
            format!("{name} not found (checked {env_name} and absolute PATH directories)")
        })
}
// ast-grep 실행 파일 지정 환경변수
pub const AST_GREP_ENV: &str = "RUST_FS_MCP_AST_GREP";
// ast-grep 미설치 안내 (Linux sg는 무관 명령)
pub const AST_GREP_MISSING: &str = "ast-grep CLI not found (checked RUST_FS_MCP_AST_GREP, ast-grep beside the rust-fs-mcp executable on Windows, ast-grep on PATH, and the npm @ast-grep/cli package beside an ast-grep.cmd shim); install it (cargo install ast-grep --locked, npm i -g @ast-grep/cli, brew install ast-grep, or a release binary from https://github.com/ast-grep/ast-grep/releases) or set RUST_FS_MCP_AST_GREP to the ast-grep executable, then retry";
// npm 플랫폼 패키지 (postinstall 링크 누락 대비)
const NPM_PLATFORM_PACKAGES: [&str; 3] = [
    "cli-win32-x64-msvc",
    "cli-win32-arm64-msvc",
    "cli-win32-ia32-msvc",
];
// ast-grep 경로 캐시 (성공만 저장)
static AST_GREP_PROGRAM: OnceLock<PathBuf> = OnceLock::new();
pub(crate) fn ast_grep_program() -> Result<&'static Path, String> {
    if let Some(program) = AST_GREP_PROGRAM.get() {
        return Ok(program);
    }
    let cwd = std::env::current_dir().ok();
    let exe = std::env::current_exe().ok();
    let search_path = std_search_path(std::env::var_os("PATH"));
    let resolved = resolve_ast_grep(
        search_path.as_deref(),
        std::env::var_os(AST_GREP_ENV).as_deref(),
        cwd.as_deref(),
        exe.as_deref().and_then(Path::parent),
        &|candidate| candidate.is_file(),
    )?;
    Ok(AST_GREP_PROGRAM.get_or_init(|| resolved))
}
// std Command 의 Windows 탐색 순서 보존 (System32, Windows 폴더를 PATH 앞에)
fn std_search_path(path_var: Option<OsString>) -> Option<OsString> {
    if !cfg!(windows) {
        return path_var;
    }
    let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from) else {
        return path_var;
    };
    let mut dirs = vec![root.join("System32"), root];
    if let Some(path_var) = &path_var {
        dirs.extend(std::env::split_paths(path_var));
    }
    std::env::join_paths(dirs).ok().or(path_var)
}
// 환경변수, 서버 폴더(Windows), PATH, npm 네이티브 바이너리 순 (sg 제외, 절대 경로만)
fn resolve_ast_grep(
    path_var: Option<&OsStr>,
    explicit: Option<&OsStr>,
    cwd: Option<&Path>,
    exe_dir: Option<&Path>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let binary = if cfg!(windows) {
        "ast-grep.exe"
    } else {
        "ast-grep"
    };
    let mut shim_dirs: Vec<PathBuf> = Vec::new();
    let mut wrapper: Option<PathBuf> = None;
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        // 1. 지정값 (자식 cwd 무관 절대 경로)
        let given = Path::new(explicit);
        let program = match cwd {
            Some(cwd) if given.is_relative() => cwd.join(given),
            _ => given.to_path_buf(),
        };
        if !program.is_absolute() {
            return Err(format!(
                "{AST_GREP_ENV} is set to the relative path {}, which cannot be resolved against the server working directory; set an absolute path",
                given.display()
            ));
        }
        if !is_file(&program) {
            return Err(format!(
                "{AST_GREP_ENV} is set to {}, which is not an existing file; point it at the ast-grep executable or unset it",
                program.display()
            ));
        }
        // Windows 래퍼 스크립트는 옆 npm 패키지로 치환
        let script = cfg!(windows)
            && program
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| {
                    ["cmd", "bat", "ps1"]
                        .iter()
                        .any(|wrapper| ext.eq_ignore_ascii_case(wrapper))
                });
        if !script {
            return Ok(program);
        }
        shim_dirs.extend(program.parent().map(Path::to_path_buf));
        wrapper = Some(program);
    } else {
        // 2. 서버 실행 파일 폴더 (std Command의 Windows 첫 탐색 위치)
        if cfg!(windows)
            && let Some(dir) = exe_dir.filter(|dir| dir.is_absolute())
            && is_file(&dir.join(binary))
        {
            return Ok(dir.join(binary));
        }

        // 3. PATH 절대 경로 항목 (빈·상대 항목 제외)
        let dirs: Vec<PathBuf> = path_var
            .map(|paths| {
                std::env::split_paths(paths)
                    .filter(|dir| dir.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(found) = dirs
            .iter()
            .map(|dir| dir.join(binary))
            .find(|candidate| is_file(candidate))
        {
            return Ok(found);
        }
        // npm 래퍼만 있는 PATH 폴더 (Windows)
        if cfg!(windows) {
            shim_dirs = dirs
                .into_iter()
                .filter(|dir| is_file(&dir.join("ast-grep.cmd")))
                .collect();
        }
    }

    // 4. 래퍼 폴더의 npm 네이티브 바이너리
    for dir in &shim_dirs {
        let mut module_roots = vec![dir.join("node_modules")];
        // 로컬 node_modules/.bin 래퍼
        if dir.file_name() == Some(OsStr::new(".bin"))
            && let Some(modules) = dir.parent()
        {
            module_roots.push(modules.to_path_buf());
        }
        for modules in &module_roots {
            let cli = modules.join("@ast-grep").join("cli");
            let mut candidates = vec![cli.join(binary)];
            for package in NPM_PLATFORM_PACKAGES {
                let nested = cli.join("node_modules").join("@ast-grep").join(package);
                candidates.push(nested.join(binary));
                candidates.push(modules.join("@ast-grep").join(package).join(binary));
            }
            if let Some(found) = candidates.into_iter().find(|candidate| is_file(candidate)) {
                return Ok(found);
            }
        }
    }
    match wrapper {
        Some(wrapper) => Err(format!(
            "{AST_GREP_ENV} is set to {}, a script wrapper rather than the native ast-grep executable, and no npm @ast-grep/cli binary was found beside it; a timeout could not stop the process it launches, so point {AST_GREP_ENV} at ast-grep.exe (for an npm install: <npm prefix>\\node_modules\\@ast-grep\\cli\\ast-grep.exe)",
            wrapper.display()
        )),
        None => Err(AST_GREP_MISSING.to_string()),
    }
}
// ast-grep --version 캐시 (성공만 저장)
static AST_GREP_VERSION: OnceLock<String> = OnceLock::new();
pub fn ast_grep_version() -> Result<&'static str, String> {
    if let Some(version) = AST_GREP_VERSION.get() {
        return Ok(version);
    }
    let program = ast_grep_program()?;
    let output = run_external(
        ExternalTool::AstGrep,
        &["--version".to_string()],
        None,
        Some(10_000),
    )?;
    let first_line = output.stdout.lines().next().unwrap_or("").trim();
    let Some(version) = first_line.strip_prefix("ast-grep ").map(str::trim) else {
        return Err(format!(
            "'{}' is not the ast-grep CLI (--version printed {first_line:?}, exit {:?}); {AST_GREP_MISSING}",
            program.display(),
            output.status_code
        ));
    };
    if output.status_code != Some(0) || version.is_empty() {
        return Err(format!(
            "ast-grep --version failed (exit {:?}): {}",
            output.status_code,
            output.stderr.trim()
        ));
    }
    Ok(AST_GREP_VERSION.get_or_init(|| version.to_string()))
}
// spawn 실패 메시지 (ast-grep 부재 시 설치 안내)
fn spawn_error_message(tool: ExternalTool, error: &std::io::Error) -> String {
    if tool == ExternalTool::AstGrep && error.kind() == std::io::ErrorKind::NotFound {
        return AST_GREP_MISSING.to_string();
    }
    format!(
        "Failed to start {} from PATH: {error}. Ensure '{}' is installed and on PATH.",
        tool.backend_name(),
        tool.command_name()
    )
}
#[derive(Debug)]
pub struct ToolOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub backend: &'static str,
    // 출력 상한 도달 (종료 코드 무효)
    pub stdout_capped: bool,
}
// 파이프 버퍼 상한 (응답은 수십 KB)
pub const MAX_PIPE_BYTES: u64 = 16 * 1024 * 1024;
// 자식 종료 확인 주기 (파이프 이벤트는 즉시 수신)
const EXIT_POLL: Duration = Duration::from_millis(10);
// 자식 종료 뒤 파이프 대기 중 취소 확인 주기
const CANCEL_POLL: Duration = Duration::from_millis(50);
// 자식 종료 뒤 열린 파이프의 무출력 한도와 전체 한도 (리더가 밀린 출력을 다 전달한 시점부터)
const PIPE_QUIET: Duration = Duration::from_secs(2);
const PIPE_SETTLE: Duration = Duration::from_secs(4);
// Runs a PATH command and returns its collected stdout / stderr.
pub fn run_external(
    tool: ExternalTool,
    args: &[String],
    cwd: Option<&Path>,
    timeout_ms: Option<u64>,
) -> Result<ToolOutput, String> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(120_000));
    run_path(tool, args, cwd, timeout, None)
}
// Runs a git command that writes to the repository; when it is stopped, no lock file of it stays behind.
pub(crate) fn run_git_change(
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    change: GitChange,
) -> Result<ToolOutput, String> {
    let timeout = Duration::from_millis(timeout_ms);
    run_path(ExternalTool::Git, args, Some(cwd), timeout, Some(change))
}
fn run_path(
    tool: ExternalTool,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    change: Option<GitChange>,
) -> Result<ToolOutput, String> {
    let output = collect_output(tool, args, cwd, timeout, change, None)?;
    Ok(ToolOutput {
        status_code: output.status_code,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        backend: tool.backend_name(),
        stdout_capped: output.stdout_capped,
    })
}
// 원시 출력 바이트 (디코딩 전)
#[derive(Debug)]
pub(crate) struct ByteOutput {
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    // 출력 상한 도달 (종료 코드 무효)
    pub(crate) stdout_capped: bool,
}
// Runs a command and returns its raw stdout / stderr bytes and exit code.
pub(crate) fn run_external_bytes(
    tool: ExternalTool,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<ByteOutput, String> {
    collect_output(tool, args, cwd, timeout, None, None)
}
// Runs a read-only git command that takes its arguments from stdin.
pub(crate) fn run_git_with_input(
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    input: Vec<u8>,
) -> Result<ByteOutput, String> {
    collect_output(
        ExternalTool::Git,
        args,
        Some(cwd),
        timeout,
        None,
        Some(input),
    )
}
fn collect_output(
    tool: ExternalTool,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    change: Option<GitChange>,
    input: Option<Vec<u8>>,
) -> Result<ByteOutput, String> {
    let budget = CallBudget::start(timeout);
    if budget.is_cancelled() {
        return Err(stop_message(tool, BudgetEnd::Cancelled, timeout));
    }
    let program = tool.resolve_command()?;
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut spawned = spawn_child(tool, &program, args, cwd, change, stdin)?;
    let stdout = spawned
        .child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture stdout".to_string())?;
    let stderr = spawned
        .child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture stderr".to_string())?;

    // 입력 전달 스레드 (먼저 끝난 자식의 쓰기 오류는 종료 코드로 판정)
    if let (Some(input), Some(mut pipe)) = (input, spawned.child.stdin.take()) {
        thread::spawn(move || pipe.write_all(&input));
    }

    // 파이프 리더 스레드
    let (chunk_tx, chunks) = mpsc::channel::<PipeChunk>();
    let stderr_tx = chunk_tx.clone();
    let readers = PipeReaders {
        chunks,
        waiting: [Arc::default(), Arc::default()],
    };
    let [stdout_waiting, stderr_waiting] = readers.waiting.clone();
    thread::spawn(move || forward_pipe(stdout, true, &chunk_tx, &stdout_waiting));
    thread::spawn(move || forward_pipe(stderr, false, &stderr_tx, &stderr_waiting));
    collect_chunks(tool, &mut spawned, &readers, &budget, timeout)
}
fn collect_chunks(
    tool: ExternalTool,
    spawned: &mut ProcessTree,
    readers: &PipeReaders,
    budget: &CallBudget,
    timeout: Duration,
) -> Result<ByteOutput, String> {
    // 1. 수집 루프
    let deadline = budget.deadline();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut open = 2usize;
    let mut capped = false;
    let mut exited: Option<(ExitStatus, Instant)> = None;
    // 종료 뒤 리더가 밀린 출력을 다 전달한 시각
    let mut caught_up: Option<Instant> = None;
    let mut last_chunk = Instant::now();
    let mut failure = None;
    while failure.is_none() {
        // 호출 취소
        if budget.is_cancelled() {
            failure = Some(stop_message(tool, BudgetEnd::Cancelled, timeout));
            continue;
        }
        spawned.watch();

        // 도구 자신의 종료
        if exited.is_none() {
            match spawned.child.try_wait() {
                Ok(status) => exited = status.map(|status| (status, Instant::now())),
                Err(error) => {
                    failure = Some(format!(
                        "Failed to wait for {}: {error}",
                        tool.backend_name()
                    ));
                    continue;
                }
            }
        }
        if exited.is_some() && open == 0 {
            break;
        }

        // 다음 이벤트까지 대기 한도
        let now = Instant::now();
        if caught_up.is_none() && exited.is_some() && readers.are_waiting() {
            caught_up = Some(now);
        }
        let settle_end =
            caught_up.map(|at| (last_chunk.max(at) + PIPE_QUIET).min(at + PIPE_SETTLE));
        let wait = match settle_end {
            Some(end) => end
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(1), CANCEL_POLL),
            // 파이프만 먼저 닫힌 자식은 곧 종료
            None if open == 0 => Duration::from_millis(1),
            None => EXIT_POLL,
        };
        let received = if open == 0 {
            thread::sleep(wait);
            None
        } else {
            readers.chunks.recv_timeout(wait).ok()
        };
        // 자손이 잡은 파이프는 기다리지 않음 (대기 중인 리더가 앞서 보낸 조각은 수신)
        let is_settled = settle_end.is_some_and(|end| Instant::now() >= end);
        let received = match received {
            None if is_settled && readers.are_waiting() => match readers.chunks.try_recv() {
                Ok(chunk) => Some(chunk),
                Err(_) => break,
            },
            received => received,
        };
        // 종료한 자식의 밀린 출력은 기한 뒤에도 한도까지 기다림
        let (end, grace) = exited.map_or((deadline, Duration::ZERO), |(_, at)| {
            (deadline.max(at), PIPE_SETTLE)
        });
        let sent = received
            .as_ref()
            .map_or_else(Instant::now, |chunk| chunk.sent);
        if caught_up.is_none() && sent.saturating_duration_since(end) > grace {
            failure = Some(stop_message(tool, BudgetEnd::TimedOut, timeout));
            continue;
        }
        let Some(chunk) = received else {
            continue;
        };
        if caught_up.is_some_and(|at| chunk.sent > at + PIPE_SETTLE) {
            break;
        }

        // 출력 적재 (stdout 상한 도달 시 자식 종료)
        last_chunk = Instant::now();
        let bytes = match chunk.read {
            Ok(bytes) => bytes,
            Err(error) => {
                failure = Some(format!("Failed to read external tool output: {error}"));
                continue;
            }
        };
        if bytes.is_empty() {
            open -= 1;
            continue;
        }
        let kept = if chunk.is_stdout {
            &mut stdout
        } else {
            &mut stderr
        };
        let room = MAX_PIPE_BYTES as usize - kept.len();
        kept.extend_from_slice(bytes.get(..room).unwrap_or(&bytes));
        if chunk.is_stdout && bytes.len() > room && !capped {
            capped = true;
            spawned.stop();
        }
    }

    // 2. 실패 시 자식 회수
    if let Some(failure) = failure {
        spawned.stop();
        return Err(failure);
    }
    let status_code = exited
        .filter(|_| !capped)
        .and_then(|(status, _)| status.code());

    Ok(ByteOutput {
        status_code,
        stdout,
        stderr,
        stdout_capped: capped,
    })
}
// 기한 또는 취소로 끝난 실행의 오류 문구
fn stop_message(tool: ExternalTool, end: BudgetEnd, timeout: Duration) -> String {
    match end {
        BudgetEnd::TimedOut => {
            format!(
                "{} timed out after {}ms",
                tool.backend_name(),
                timeout.as_millis()
            )
        }
        BudgetEnd::Cancelled => format!("{} was cancelled", tool.backend_name()),
    }
}
// 파이프 조각 (빈 조각은 EOF)
struct PipeChunk {
    sent: Instant,
    is_stdout: bool,
    read: std::io::Result<Vec<u8>>,
}
struct PipeReaders {
    chunks: mpsc::Receiver<PipeChunk>,
    // 읽기 대기 또는 종료 (앞 조각 송신 완료)
    waiting: [Arc<AtomicBool>; 2],
}
impl PipeReaders {
    fn are_waiting(&self) -> bool {
        self.waiting.iter().all(|flag| flag.load(Ordering::Acquire))
    }
}
// 파이프를 조각으로 전달하고, 수신측이 끝난 뒤에는 자손이 막히지 않게 비움
fn forward_pipe<R: Read>(
    mut pipe: R,
    is_stdout: bool,
    chunks: &mpsc::Sender<PipeChunk>,
    is_waiting: &AtomicBool,
) {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        is_waiting.store(true, Ordering::Release);
        let read = match pipe.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read.map(|size| buffer.get(..size).unwrap_or_default().to_vec()),
        };
        is_waiting.store(false, Ordering::Release);
        let ended = !matches!(&read, Ok(bytes) if !bytes.is_empty());
        let chunk = PipeChunk {
            sent: Instant::now(),
            is_stdout,
            read,
        };
        let received = chunks.send(chunk).is_ok();
        if ended {
            is_waiting.store(true, Ordering::Release);
            return;
        }
        if !received {
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            return;
        }
    }
}
// 명령 구성과 spawn (도구별 인자·창 플래그)
fn spawn_child(
    tool: ExternalTool,
    program: &OsStr,
    args: &[String],
    cwd: Option<&Path>,
    change: Option<GitChange>,
    stdin: Stdio,
) -> Result<ProcessTree, String> {
    let mut command = Command::new(program);
    if tool == ExternalTool::Git {
        // 비ASCII 경로 원문, 선택적 락 억제
        command.args(["-c", "core.quotepath=false"]);
        command.env("GIT_OPTIONAL_LOCKS", "0");
        // 상속 콘솔 자격 증명 프롬프트 차단
        command.env("GIT_TERMINAL_PROMPT", "0");
    }
    if change.is_some() {
        // 잠금 파일 주인 표시 (중단 뒤 자기 잠금만 삭제)
        command.args(["-c", "core.lockfilePid=true"]);
    }
    command.args(args);
    command.stdin(stdin);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    // 콘솔 없는 부모(windowsHide로 상주하는 MCP 서버)가 콘솔 자식(git 등)을 기본 플래그로
    // spawn하면 Windows가 자식용 새 콘솔 창을 만들어 깜빡이므로 CREATE_NO_WINDOW로 억제한다.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // 서버 콘솔 상속 (자식별 conhost 생략)
        let flags = if console_attached() {
            0
        } else {
            CREATE_NO_WINDOW
        };
        command.creation_flags(flags);
    }
    ProcessTree::start(&mut command, change, tool == ExternalTool::Git)
        .map_err(|error| spawn_error_message(tool, &error))
}
// 서버 콘솔 연결 여부 (1회 판정)
#[cfg(windows)]
fn console_attached() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(process_list: *mut u32, process_count: u32) -> u32;
    }
    static ATTACHED: OnceLock<bool> = OnceLock::new();
    *ATTACHED.get_or_init(|| {
        let mut first = 0u32;
        // SAFETY: 길이 1 버퍼, 호출 중에만 쓰기
        let attached = unsafe { GetConsoleProcessList(&mut first, 1) };
        attached > 0
    })
}
#[derive(Debug)]
pub struct StreamOutput {
    pub status_code: Option<i32>,
    pub stderr: String,
    // 출력 상한 도달 (종료 코드 무효)
    pub stdout_capped: bool,
    // 기한 도달로 종료 (받은 줄만 유효)
    pub timed_out: bool,
}
// Runs a PATH command and hands each stdout line to on_line as it arrives.
// Output sent before the deadline still counts; past it the child is killed and the lines delivered so far stand (timed_out). A cancelled call is an error.
pub fn run_external_lines(
    tool: ExternalTool,
    args: &[String],
    cwd: Option<&Path>,
    timeout_ms: Option<u64>,
    on_line: &mut dyn FnMut(&str),
) -> Result<StreamOutput, String> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(120_000));
    let budget = CallBudget::start(timeout);
    if budget.is_cancelled() {
        return Err(stop_message(tool, BudgetEnd::Cancelled, timeout));
    }
    let program = tool.resolve_command()?;
    let mut spawned = spawn_child(tool, &program, args, cwd, None, Stdio::null())?;
    let (Some(stdout), Some(stderr)) = (spawned.child.stdout.take(), spawned.child.stderr.take())
    else {
        spawned.stop();
        return Err("Failed to capture stdout / stderr".to_string());
    };
    let streamed = stream_pipes(
        stdout,
        stderr,
        &budget,
        &mut |step| match step {
            StreamStep::Waiting => spawned.watch(),
            StreamStep::Stop => spawned.stop(),
        },
        on_line,
    );
    // 실패 경로도 자식 회수 (kill 후)
    let status = spawned.child.wait();
    let streamed = streamed?;
    if streamed.cancelled {
        return Err(stop_message(tool, BudgetEnd::Cancelled, timeout));
    }
    let status =
        status.map_err(|error| format!("Failed to wait for {}: {error}", tool.backend_name()))?;
    Ok(StreamOutput {
        status_code: status.code(),
        stderr: String::from_utf8_lossy(&streamed.stderr).into_owned(),
        stdout_capped: streamed.capped,
        timed_out: streamed.timed_out,
    })
}
struct Streamed {
    stderr: Vec<u8>,
    capped: bool,
    timed_out: bool,
    cancelled: bool,
}
// 분배 루프가 자식 소유자에게 알리는 시점
#[derive(Clone, Copy, Eq, PartialEq)]
enum StreamStep {
    Waiting,
    Stop,
}
enum PipeEvent {
    Stdout(Vec<u8>),
    // 상한 도달 여부
    StdoutEnd(std::io::Result<bool>),
    StderrEnd(std::io::Result<(Vec<u8>, bool)>),
}
// stdout 줄 분배 루프 (상한·기한·취소·읽기 오류 시 Stop)
fn stream_pipes<O, E>(
    stdout: O,
    stderr: E,
    budget: &CallBudget,
    notify: &mut dyn FnMut(StreamStep),
    on_line: &mut dyn FnMut(&str),
) -> Result<Streamed, String>
where
    O: Read + Send + 'static,
    E: Read + Send + 'static,
{
    // 1. 파이프 리더 스레드 (송신 시각 동봉)
    let (event_tx, event_rx) = mpsc::channel::<(Instant, PipeEvent)>();
    let stderr_tx = event_tx.clone();
    thread::spawn(move || {
        let end = read_pipe(stderr);
        let _ = stderr_tx.send((Instant::now(), PipeEvent::StderrEnd(end)));
    });
    thread::spawn(move || {
        let mut stdout = stdout;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut room = MAX_PIPE_BYTES;
        let end = loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break Ok(false),
                Ok(read) => {
                    let kept = (read as u64).min(room);
                    room -= kept;
                    let chunk = buffer.get(..kept as usize).unwrap_or_default().to_vec();
                    // 수신측 종료 (기한 도달)
                    if event_tx
                        .send((Instant::now(), PipeEvent::Stdout(chunk)))
                        .is_err()
                    {
                        return;
                    }
                    if kept < read as u64 {
                        break Ok(true);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => break Err(error),
            }
        };
        let _ = event_tx.send((Instant::now(), PipeEvent::StdoutEnd(end)));
    });

    // 2. 이벤트 루프
    let mut streamed = Streamed {
        stderr: Vec::new(),
        capped: false,
        timed_out: false,
        cancelled: false,
    };
    let mut pending: Vec<u8> = Vec::new();
    let mut open = 2usize;
    while open > 0 {
        notify(StreamStep::Waiting);
        let event = match recv_by_deadline(&event_rx, budget) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                streamed.cancelled = budget.is_cancelled();
                if !streamed.cancelled && Instant::now() < budget.deadline() {
                    continue;
                }
                notify(StreamStep::Stop);
                streamed.timed_out = !streamed.cancelled;
                return Ok(streamed);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            PipeEvent::Stdout(chunk) => {
                pending.extend_from_slice(&chunk);
                let mut start = 0usize;
                while let Some(rest) = pending.get(start..)
                    && let Some(offset) = memchr::memchr(b'\n', rest)
                {
                    let line = rest.get(..offset).unwrap_or_default();
                    on_line(&String::from_utf8_lossy(
                        line.strip_suffix(b"\r").unwrap_or(line),
                    ));
                    start += offset + 1;
                }
                pending.drain(..start);
            }
            PipeEvent::StdoutEnd(Ok(capped)) => {
                open -= 1;
                // 잘린 마지막 줄 버림
                if capped {
                    streamed.capped = true;
                    pending.clear();
                    notify(StreamStep::Stop);
                }
            }
            PipeEvent::StderrEnd(Ok((bytes, _))) => {
                open -= 1;
                streamed.stderr = bytes;
            }
            PipeEvent::StdoutEnd(Err(error)) | PipeEvent::StderrEnd(Err(error)) => {
                notify(StreamStep::Stop);
                return Err(format!("Failed to read external tool output: {error}"));
            }
        }
    }

    // 3. 개행 없는 마지막 줄
    if !pending.is_empty() {
        on_line(&String::from_utf8_lossy(
            pending.strip_suffix(b"\r").unwrap_or(&pending),
        ));
    }
    Ok(streamed)
}
// 기한 전 송신 이벤트 수신 (기한 뒤 큐 잔여분 포함)
// 취소나 확인 주기 경과도 Timeout
fn recv_by_deadline<T>(
    events: &mpsc::Receiver<(Instant, T)>,
    budget: &CallBudget,
) -> Result<T, mpsc::RecvTimeoutError> {
    if budget.is_cancelled() {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    // 기한 도달 후 대기 없는 큐 확인
    let wait = budget.next_wait().unwrap_or_default().min(CANCEL_POLL);
    let (sent, event) = match events.recv_timeout(wait) {
        Err(mpsc::RecvTimeoutError::Timeout) => events.try_recv().map_err(|error| match error {
            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
            mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
        })?,
        received => received?,
    };
    // 기한 뒤 송신분 (미완료 실행)
    if sent > budget.deadline() {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    Ok(event)
}
// 상한까지 읽기 (초과 여부 반환)
fn read_pipe<R: Read>(pipe: R) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    pipe.take(MAX_PIPE_BYTES + 1).read_to_end(&mut bytes)?;
    let capped = bytes.len() as u64 > MAX_PIPE_BYTES;
    bytes.truncate(MAX_PIPE_BYTES as usize);
    Ok((bytes, capped))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::call::budget::stopwatch::Stopwatch;
    use crate::core::cancel::enter_cancel_scope;
    use std::collections::{HashSet, VecDeque};

    // 끝까지 기다린 결과(40초 스크립트)와 구분되는 상한
    const CEILING: Duration = Duration::from_secs(30);

    // 가짜 파일 트리 존재 판정 (상대 경로는 root/server 기준)
    fn fake_tree(root: &Path, files: &[&str]) -> impl Fn(&Path) -> bool + use<> {
        let known: HashSet<PathBuf> = files
            .iter()
            .map(|file| {
                file.split('/')
                    .fold(root.to_path_buf(), |path, part| path.join(part))
            })
            .collect();
        let server_cwd = root.join("server");
        move |candidate| known.contains(&server_cwd.join(candidate))
    }
    fn fake_root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\fake" } else { "/fake" })
    }
    fn path_var(root: &Path, dirs: &[&str]) -> OsString {
        std::env::join_paths(dirs.iter().map(|dir| {
            if dir.is_empty() {
                PathBuf::new()
            } else {
                dir.split('/')
                    .fold(root.to_path_buf(), |path, part| path.join(part))
            }
        }))
        .unwrap()
    }
    // 청크 소진 신호 뒤 송신측 drop 까지 대기
    struct GateReader {
        chunks: VecDeque<Vec<u8>>,
        emptied: mpsc::Sender<Instant>,
        gate: mpsc::Receiver<()>,
    }
    impl Read for GateReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some(chunk) = self.chunks.pop_front() else {
                let _ = self.emptied.send(Instant::now());
                let _ = self.gate.recv();
                return Ok(0);
            };
            let size = chunk.len().min(buffer.len());
            buffer[..size].copy_from_slice(&chunk[..size]);
            Ok(size)
        }
    }
    // 예정 시각 청크, 읽기 시각 신호 (앞 청크 송신 완료)
    struct ScheduledReader {
        chunks: VecDeque<(Option<Instant>, Vec<u8>)>,
        reads: mpsc::Sender<Instant>,
    }
    impl Read for ScheduledReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.reads.send(Instant::now());
            let Some((at, chunk)) = self.chunks.pop_front() else {
                return Ok(0);
            };
            if let Some(at) = at {
                thread::sleep(at.saturating_duration_since(Instant::now()));
            }
            let size = chunk.len().min(buffer.len());
            buffer[..size].copy_from_slice(&chunk[..size]);
            Ok(size)
        }
    }

    #[test]
    fn pipe_reads_stop_at_the_cap() {
        let oversized = vec![b'x'; MAX_PIPE_BYTES as usize + 10];
        let (bytes, capped) = read_pipe(std::io::Cursor::new(oversized)).unwrap();
        assert!(capped);
        assert_eq!(bytes.len() as u64, MAX_PIPE_BYTES);
        let (bytes, capped) = read_pipe(std::io::Cursor::new(b"small".to_vec())).unwrap();
        assert!(!capped);
        assert_eq!(bytes, b"small");
    }
    #[test]
    fn relative_path_entries_never_resolve_binaries() {
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("rust-fs-mcp-relpath-{}", std::process::id()));
        let absolute = root.join("abs");
        std::fs::create_dir_all(&absolute).unwrap();
        let file = if cfg!(windows) { "git.exe" } else { "git" };
        std::fs::write(absolute.join(file), b"").unwrap();
        // 상대 항목 무시, 절대 항목만 채택
        let relative = Path::new("target").join("definitely-relative");
        let only_relative = std::env::join_paths([relative.clone()]).unwrap();
        assert_eq!(find_in_dirs(&only_relative, "git"), None);
        let mixed = std::env::join_paths([relative, absolute.clone()]).unwrap();
        assert_eq!(find_in_dirs(&mixed, "git"), Some(absolute.join(file)));
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn std_search_order_puts_system_dirs_before_path() {
        // 플랫폼별 구분자 없는 절대 경로
        let tools = if cfg!(windows) { "C:/tools" } else { "/tools" };
        let path = std::env::join_paths([Path::new(tools)]).unwrap();
        let searched = std_search_path(Some(path.clone())).unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&searched).collect();
        if cfg!(windows)
            && let Some(root) = std::env::var_os("SystemRoot")
        {
            let root = PathBuf::from(root);
            assert_eq!(dirs[0], root.join("System32"));
            assert_eq!(dirs[1], root);
            assert_eq!(dirs[2], PathBuf::from(tools));
        } else {
            assert_eq!(searched, path);
        }
    }
    #[test]
    fn missing_ast_grep_gets_install_guidance() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let message = spawn_error_message(ExternalTool::AstGrep, &missing);
        assert_eq!(message, AST_GREP_MISSING);
        assert!(message.contains("cargo install ast-grep --locked"));
        assert!(message.contains("set RUST_FS_MCP_AST_GREP"), "{message}");
        // 기존 도구 문구 유지
        let git = spawn_error_message(ExternalTool::Git, &missing);
        assert!(
            git.starts_with("Failed to start path-git from PATH: "),
            "{git}"
        );
        assert!(
            git.ends_with(". Ensure 'git' is installed and on PATH."),
            "{git}"
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let other = spawn_error_message(ExternalTool::AstGrep, &denied);
        assert!(
            other.starts_with("Failed to start path-ast-grep from PATH: "),
            "{other}"
        );
    }
    #[test]
    fn unbounded_timeout_does_not_overflow_the_deadline() {
        let output = run_path(
            ExternalTool::Git,
            &["--version".to_string()],
            None,
            Duration::MAX,
            None,
        )
        .unwrap();
        assert_eq!(output.status_code, Some(0));
        assert!(
            output.stdout.starts_with("git version"),
            "{}",
            output.stdout
        );
    }
    #[test]
    fn git_children_run_with_prompts_disabled() {
        // 셸 별칭으로 자식 환경 확인
        let alias = "alias.rfm-env=!echo $GIT_TERMINAL_PROMPT/$GIT_OPTIONAL_LOCKS";
        let output = run_external(
            ExternalTool::Git,
            &["-c".to_string(), alias.to_string(), "rfm-env".to_string()],
            None,
            Some(30_000),
        )
        .unwrap();
        assert_eq!(output.status_code, Some(0), "{}", output.stderr);
        assert_eq!(output.stdout.trim(), "0/0");
    }
    // git 셸 별칭으로 sh 스크립트 실행
    fn run_script(script: &str, timeout_ms: u64) -> Result<ToolOutput, String> {
        let alias = format!("alias.rfm-run=!{script}");
        run_external(
            ExternalTool::Git,
            &["-c".to_string(), alias, "rfm-run".to_string()],
            None,
            Some(timeout_ms),
        )
    }
    #[test]
    fn background_child_does_not_hold_a_finished_run() {
        let watch = Stopwatch::start();
        let output = run_script("echo out; echo err >&2; sleep 40 &", 60_000).unwrap();
        let lap = watch.stop();
        lap.check(lap.took, Duration::from_secs(8), CEILING);
        assert_eq!(output.status_code, Some(0), "{}", output.stderr);
        assert_eq!(output.stdout.trim(), "out");
        assert_eq!(output.stderr.trim(), "err");
    }
    #[test]
    fn output_written_right_before_exit_is_complete() {
        let size = 6_000_000usize;
        let write = format!("head -c {size} /dev/zero | tr '\\0' x");
        for script in [write.clone(), format!("sleep 40 & {write}")] {
            let watch = Stopwatch::start();
            let output = run_script(&format!("{script}; printf end; exit 3 #"), 60_000).unwrap();
            let lap = watch.stop();
            lap.check(lap.took, Duration::from_secs(12), CEILING);
            assert_eq!(output.status_code, Some(3), "{script}: {}", output.stderr);
            assert_eq!(output.stdout.len(), size + 3, "{script}");
            assert!(output.stdout.ends_with("xend"), "{script}");
        }
    }
    #[test]
    fn output_of_a_late_reader_is_complete() {
        let program = ExternalTool::Git.resolve_command().unwrap();
        let args = ["--version".to_string()];
        let budget = CallBudget::start(Duration::from_secs(60));
        let mut spawned = spawn_child(
            ExternalTool::Git,
            &program,
            &args,
            None,
            None,
            Stdio::null(),
        )
        .unwrap();
        let stdout = spawned.child.stdout.take().unwrap();
        let stderr = spawned.child.stderr.take().unwrap();
        let (chunk_tx, chunks) = mpsc::channel();
        let stderr_tx = chunk_tx.clone();
        let readers = PipeReaders {
            chunks,
            waiting: [Arc::default(), Arc::default()],
        };
        let [stdout_waiting, stderr_waiting] = readers.waiting.clone();
        // 자식 종료 뒤 두 한도를 모두 넘겨 시작하는 리더
        thread::spawn(move || {
            thread::sleep(PIPE_SETTLE + Duration::from_secs(1));
            forward_pipe(stdout, true, &chunk_tx, &stdout_waiting);
        });
        thread::spawn(move || forward_pipe(stderr, false, &stderr_tx, &stderr_waiting));
        let timeout = Duration::from_secs(60);
        let output =
            collect_chunks(ExternalTool::Git, &mut spawned, &readers, &budget, timeout).unwrap();
        assert_eq!(output.status_code, Some(0));
        assert!(output.stdout.starts_with(b"git version"));
    }
    #[test]
    fn output_past_the_cap_has_no_exit_code() {
        let output = run_script("head -c 17000000 /dev/zero #", 60_000).unwrap();
        assert!(output.stdout_capped);
        assert_eq!(output.stdout.len() as u64, MAX_PIPE_BYTES);
        assert_eq!(output.status_code, None);
    }
    #[test]
    fn chatty_background_child_is_cut_off() {
        let script = "echo out; (i=0; while [ $((i+=1)) -le 40 ]; do echo tick; sleep 1; done) &";
        let watch = Stopwatch::start();
        let output = run_script(script, 60_000).unwrap();
        let lap = watch.stop();
        lap.check(lap.took, Duration::from_secs(9), CEILING);
        assert!(output.stdout.contains("out"), "{}", output.stdout);
    }
    #[test]
    fn running_tool_still_times_out() {
        let limit = Duration::from_millis(500);
        let watch = Stopwatch::start();
        let error = run_script("exec >&- 2>&-; sleep 40", 500).unwrap_err();
        let lap = watch.stop();
        assert!(error.contains("timed out after 500ms"), "{error}");
        assert!(lap.took >= limit, "{lap:?}");
        lap.check(lap.took, limit + Duration::from_secs(2), CEILING);
    }
    #[test]
    fn stopped_git_run_ends_its_descendants_at_once() {
        let dir = std::env::temp_dir().join(format!("rfm-stop-tree-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 느린 장비에서 스크립트 시작 전에 지난 기한은 더 길게 재구성
        let (mut has_timed_out, mut has_cancelled) = (false, false);
        for (name, timeout_ms) in [
            ("timeout", 2_000),
            ("timeout", 8_000),
            ("timeout", 25_000),
            ("cancel", 60_000),
        ] {
            if name == "timeout" && has_timed_out {
                continue;
            }
            // 손자까지 심장 박동 파일을 늘리는 스크립트
            let beat = dir.join(name);
            let target = beat.display().to_string().replace('\\', "/");
            let script = format!(
                "(i=0; while [ $((i+=1)) -lt 600 ]; do echo x >> '{target}'; sleep 0.05; done) & sleep 60 #"
            );
            let beats = || std::fs::metadata(&beat).map_or(0, |meta| meta.len());
            let flag = Arc::new(AtomicBool::new(false));
            let watch = Stopwatch::start();
            let started = Instant::now();
            let (error, late) = thread::scope(|scope| {
                let run = scope.spawn(|| {
                    let _scope = enter_cancel_scope(Some(Arc::clone(&flag)));
                    (run_script(&script, timeout_ms).unwrap_err(), Instant::now())
                });
                let mut stop_at = started + Duration::from_millis(timeout_ms);
                if name == "cancel" {
                    while beats() < 10 && started.elapsed() < CEILING {
                        thread::sleep(Duration::from_millis(10));
                    }
                    flag.store(true, Ordering::Relaxed);
                    stop_at = Instant::now();
                }
                let (error, returned) = run.join().unwrap();
                (error, returned.saturating_duration_since(stop_at))
            });
            let count = beats();
            let lap = watch.stop();
            lap.check(late, Duration::from_millis(300), CEILING);
            let expected = if name == "cancel" {
                "was cancelled".to_string()
            } else {
                format!("timed out after {timeout_ms}ms")
            };
            assert!(error.contains(&expected), "{error}");
            if count == 0 {
                continue;
            }
            has_timed_out |= name == "timeout";
            // 박동 간격보다 긴 침묵 (박동 1회 2바이트)
            let beat_gap = lap.took * 2 / u32::try_from(count).unwrap();
            thread::sleep((beat_gap * 5).clamp(Duration::from_secs(1), CEILING));
            assert_eq!(beats(), count, "{name}: a descendant is alive");
            std::fs::remove_file(&beat).unwrap();
            has_cancelled |= name == "cancel";
        }
        assert!(has_timed_out && has_cancelled, "the script never ran");
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn streamed_lines_stop_at_the_deadline() {
        // 느린 장비에서 기한 절반까지 청크가 남으면 더 길게 재구성
        for limit_ms in [300, 3_000, 20_000] {
            let (gate_tx, gate) = mpsc::channel();
            let (emptied, emptied_rx) = mpsc::channel();
            let stdout = GateReader {
                chunks: VecDeque::from([b"one\r\ntw".to_vec(), b"o\npartial".to_vec()]),
                emptied,
                gate,
            };
            let mut kills = 0usize;
            let mut lines = Vec::new();
            let limit = Duration::from_millis(limit_ms);
            let watch = Stopwatch::start();
            let started = Instant::now();
            let streamed = stream_pipes(
                stdout,
                std::io::Cursor::new(Vec::new()),
                &CallBudget::start(limit),
                &mut |step| kills += usize::from(step == StreamStep::Stop),
                &mut |line| lines.push(line.to_string()),
            )
            .unwrap();
            let lap = watch.stop();
            drop(gate_tx);
            assert!(streamed.timed_out);
            assert!(!streamed.capped);
            assert_eq!(kills, 1);
            assert!(lap.took >= limit, "{lap:?}");
            lap.check(lap.took, limit + Duration::from_millis(300), CEILING);
            let emptied_at = emptied_rx.try_recv();
            if emptied_at.is_ok_and(|at| at - started < limit / 2) {
                assert_eq!(lines, ["one", "two"]);
                return;
            }
        }
        panic!("the reader never kept up");
    }
    #[test]
    fn streamed_lines_flush_the_unterminated_tail() {
        let mut kills = 0usize;
        let mut lines = Vec::new();
        let streamed = stream_pipes(
            std::io::Cursor::new(b"a\r\nb\n\nc".to_vec()),
            std::io::Cursor::new(b"warn".to_vec()),
            &CallBudget::start(Duration::MAX),
            &mut |step| kills += usize::from(step == StreamStep::Stop),
            &mut |line| lines.push(line.to_string()),
        )
        .unwrap();
        assert!(!streamed.timed_out);
        assert_eq!(lines, ["a", "b", "", "c"]);
        assert_eq!(streamed.stderr, b"warn");
        assert_eq!(kills, 0);
    }
    #[test]
    fn streamed_events_queued_before_the_deadline_still_count() {
        // 기한 전 완주, 기한 뒤 소비 (느린 장비에서 절반까지 완주하지 못하면 더 길게 재구성)
        for limit_ms in [1_000, 5_000, 25_000] {
            let limit = Duration::from_millis(limit_ms);
            let budget = CallBudget::start(limit);
            let deadline = budget.deadline();
            let (reads, read_at) = mpsc::channel();
            let stdout = ScheduledReader {
                chunks: VecDeque::from([
                    (None, b"one\n".to_vec()),
                    (None, b"two\n".to_vec()),
                    (None, b"three".to_vec()),
                ]),
                reads: reads.clone(),
            };
            let stderr = ScheduledReader {
                chunks: VecDeque::from([(None, b"warn".to_vec())]),
                reads,
            };
            let mut kills = 0usize;
            let mut lines: Vec<String> = Vec::new();
            let mut is_early = false;
            let streamed = stream_pipes(
                stdout,
                stderr,
                &budget,
                &mut |step| kills += usize::from(step == StreamStep::Stop),
                &mut |line| {
                    if lines.is_empty() {
                        // 청크 4개와 EOF 2개
                        let last_read = read_at.iter().take(6).last().unwrap();
                        is_early = last_read < deadline - limit / 2;
                        thread::sleep(
                            deadline.saturating_duration_since(Instant::now())
                                + Duration::from_millis(200),
                        );
                    }
                    lines.push(line.to_string());
                },
            )
            .unwrap();
            if is_early {
                assert!(!streamed.timed_out);
                assert_eq!(lines, ["one", "two", "three"]);
                assert_eq!(streamed.stderr, b"warn");
                assert_eq!(kills, 0);
                return;
            }
        }
        panic!("the readers never kept up");
    }
    #[test]
    fn streamed_events_sent_after_the_deadline_are_dropped() {
        // 느린 장비에서 절반까지 첫 청크를 보내지 못하면 더 길게 재구성
        for limit_ms in [300, 3_000, 20_000] {
            let limit = Duration::from_millis(limit_ms);
            let budget = CallBudget::start(limit);
            let deadline = budget.deadline();
            let late = deadline + Duration::from_millis(100);
            let (reads, read_at) = mpsc::channel();
            let stdout = ScheduledReader {
                chunks: VecDeque::from([
                    (None, b"one\n".to_vec()),
                    (Some(late), b"late\n".to_vec()),
                ]),
                reads,
            };
            let mut kills = 0usize;
            let mut lines: Vec<String> = Vec::new();
            let streamed = stream_pipes(
                stdout,
                std::io::Cursor::new(Vec::new()),
                &budget,
                &mut |step| kills += usize::from(step == StreamStep::Stop),
                &mut |line| {
                    if lines.is_empty() {
                        thread::sleep(
                            deadline.saturating_duration_since(Instant::now())
                                + Duration::from_millis(300),
                        );
                    }
                    lines.push(line.to_string());
                },
            )
            .unwrap();
            assert!(streamed.timed_out);
            assert_eq!(kills, 1);
            let sent_at = read_at.iter().nth(1);
            if sent_at.is_some_and(|at| at < deadline - limit / 2) {
                assert_eq!(lines, ["one"]);
                return;
            }
        }
        panic!("the reader never kept up");
    }
    #[test]
    fn explicit_ast_grep_override_wins_and_must_exist() {
        let root = fake_root();
        let exists = fake_tree(
            &root,
            &["bin/ast-grep.exe", "bin/ast-grep", "opt/sg-native"],
        );
        let path = path_var(&root, &["bin"]);
        let explicit = root.join("opt").join("sg-native");
        let found = resolve_ast_grep(Some(&path), Some(explicit.as_os_str()), None, None, &exists);
        assert_eq!(found, Ok(explicit));
        let missing = root.join("opt").join("missing");
        let error = resolve_ast_grep(Some(&path), Some(missing.as_os_str()), None, None, &exists)
            .unwrap_err();
        assert!(
            error.starts_with("RUST_FS_MCP_AST_GREP is set to "),
            "{error}"
        );
        // 빈 값은 미설정
        let found =
            resolve_ast_grep(Some(&path), Some(OsStr::new("")), None, None, &exists).unwrap();
        assert_eq!(found.parent(), Some(root.join("bin").as_path()));
    }
    #[test]
    fn path_binary_first_dir_wins_and_sg_is_never_used() {
        let root = fake_root();
        let binary = if cfg!(windows) {
            "ast-grep.exe"
        } else {
            "ast-grep"
        };
        let sg_only = fake_tree(&root, &["a/sg.exe", "a/sg"]);
        let path = path_var(&root, &["", "a"]);
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, None, &sg_only),
            Err(AST_GREP_MISSING.to_string())
        );
        let first = format!("b/{binary}");
        let second = format!("c/{binary}");
        let both = fake_tree(&root, &["a/sg.exe", &first, &second]);
        let path = path_var(&root, &["a", "", "b", "c"]);
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, None, &both),
            Ok(root.join("b").join(binary))
        );
        assert_eq!(
            resolve_ast_grep(None, None, None, None, &both),
            Err(AST_GREP_MISSING.to_string())
        );
    }
    #[cfg(windows)]
    #[test]
    fn npm_shim_resolves_the_native_binary() {
        let root = fake_root();
        let path = path_var(&root, &["npm"]);
        let cases = [
            "npm/node_modules/@ast-grep/cli/ast-grep.exe",
            "npm/node_modules/@ast-grep/cli/node_modules/@ast-grep/cli-win32-arm64-msvc/ast-grep.exe",
            "npm/node_modules/@ast-grep/cli-win32-x64-msvc/ast-grep.exe",
        ];
        for native in cases {
            let exists = fake_tree(&root, &["npm/ast-grep.cmd", "npm/ast-grep", native]);
            let expected = native
                .split('/')
                .fold(root.clone(), |path, part| path.join(part));
            assert_eq!(
                resolve_ast_grep(Some(&path), None, None, None, &exists),
                Ok(expected)
            );
        }
        // 래퍼 없는 폴더는 node_modules 미탐색
        let unshimmed = fake_tree(&root, &["npm/node_modules/@ast-grep/cli/ast-grep.exe"]);
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, None, &unshimmed),
            Err(AST_GREP_MISSING.to_string())
        );
        // 로컬 node_modules/.bin 래퍼
        let local = path_var(&root, &["app/node_modules/.bin"]);
        let exists = fake_tree(
            &root,
            &[
                "app/node_modules/.bin/ast-grep.cmd",
                "app/node_modules/@ast-grep/cli/ast-grep.exe",
            ],
        );
        assert_eq!(
            resolve_ast_grep(Some(&local), None, None, None, &exists),
            Ok(root
                .join("app")
                .join("node_modules")
                .join("@ast-grep")
                .join("cli")
                .join("ast-grep.exe"))
        );
    }
    #[test]
    fn relative_ast_grep_paths_resolve_against_the_server_cwd() {
        let root = fake_root();
        let cwd = root.join("server");
        let binary = if cfg!(windows) {
            "ast-grep.exe"
        } else {
            "ast-grep"
        };
        let tools = format!("server/tools/{binary}");
        let relative_dir = format!("server/rel/{binary}");
        let absolute_dir = format!("abs/{binary}");
        let exists = fake_tree(&root, &[&tools, &relative_dir, &absolute_dir]);
        // 상대 지정값은 서버 cwd 기준 절대 경로
        let relative = Path::new("tools").join(binary);
        assert_eq!(
            resolve_ast_grep(None, Some(relative.as_os_str()), Some(&cwd), None, &exists),
            Ok(cwd.join("tools").join(binary))
        );
        // cwd 미상 시 거절
        let error =
            resolve_ast_grep(None, Some(relative.as_os_str()), None, None, &exists).unwrap_err();
        assert!(error.contains("absolute path"), "{error}");
        if cfg!(windows) {
            // 드라이브 상대 경로 거절
            let drive_relative = OsStr::new("C:tools\\ast-grep.exe");
            let error = resolve_ast_grep(None, Some(drive_relative), Some(&cwd), None, &exists)
                .unwrap_err();
            assert!(error.contains("absolute path"), "{error}");
        }
        // 상대 PATH 항목 건너뜀
        let path = std::env::join_paths([PathBuf::from("rel"), root.join("abs")]).unwrap();
        assert_eq!(
            resolve_ast_grep(Some(&path), None, Some(&cwd), None, &exists),
            Ok(root.join("abs").join(binary))
        );
        let only_relative = std::env::join_paths([PathBuf::from("rel")]).unwrap();
        assert_eq!(
            resolve_ast_grep(Some(&only_relative), None, Some(&cwd), None, &exists),
            Err(AST_GREP_MISSING.to_string())
        );
    }
    #[test]
    fn server_exe_dir_precedes_path_on_windows() {
        let root = fake_root();
        let binary = if cfg!(windows) {
            "ast-grep.exe"
        } else {
            "ast-grep"
        };
        let in_app = format!("app/{binary}");
        let in_bin = format!("bin/{binary}");
        let in_server_app = format!("server/app/{binary}");
        let exists = fake_tree(&root, &[&in_app, &in_bin, &in_server_app]);
        let path = path_var(&root, &["bin"]);
        let app = root.join("app");
        let on_path = root.join("bin").join(binary);
        // std Command 탐색 순서 (Windows만)
        let expected = if cfg!(windows) {
            app.join(binary)
        } else {
            on_path.clone()
        };
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, Some(&app), &exists),
            Ok(expected)
        );
        // 폴더에 없으면 PATH
        let empty = root.join("empty");
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, Some(&empty), &exists),
            Ok(on_path.clone())
        );
        // 상대 실행 파일 폴더 무시
        assert_eq!(
            resolve_ast_grep(Some(&path), None, None, Some(Path::new("app")), &exists),
            Ok(on_path.clone())
        );
        // 환경변수 우선
        assert_eq!(
            resolve_ast_grep(
                Some(&path),
                Some(on_path.as_os_str()),
                None,
                Some(&app),
                &exists
            ),
            Ok(on_path)
        );
    }
    #[cfg(windows)]
    #[test]
    fn wrapper_override_resolves_to_the_native_binary() {
        let root = fake_root();
        let native = "npm/node_modules/@ast-grep/cli/ast-grep.exe";
        let local = "app/node_modules/@ast-grep/cli-win32-x64-msvc/ast-grep.exe";
        let exists = fake_tree(
            &root,
            &[
                "npm/ast-grep.cmd",
                "npm/ast-grep.ps1",
                "npm/AST-GREP.BAT",
                native,
                "app/node_modules/.bin/ast-grep.cmd",
                local,
                "other/wrap.bat",
                "tools/AST-GREP.EXE",
            ],
        );
        let at = |file: &str| {
            file.split('/')
                .fold(root.clone(), |path, part| path.join(part))
        };
        let resolve =
            |file: &str| resolve_ast_grep(None, Some(at(file).as_os_str()), None, None, &exists);
        // npm 래퍼는 네이티브 exe로 치환
        for shim in ["npm/ast-grep.cmd", "npm/ast-grep.ps1", "npm/AST-GREP.BAT"] {
            assert_eq!(resolve(shim), Ok(at(native)), "{shim}");
        }
        assert_eq!(resolve("app/node_modules/.bin/ast-grep.cmd"), Ok(at(local)));
        // 해석 불가 래퍼 거절
        let error = resolve("other/wrap.bat").unwrap_err();
        assert!(
            error.contains("wrapper") && error.contains("ast-grep.exe"),
            "{error}"
        );
        // 네이티브 exe는 그대로
        assert_eq!(resolve("tools/AST-GREP.EXE"), Ok(at("tools/AST-GREP.EXE")));
    }
    #[cfg(windows)]
    #[test]
    fn tree_kill_reaches_wrapper_descendants() {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!(
            "rfm-kill-tree-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("wrapper.cmd");
        // 손자 ping (파이프 상속)
        std::fs::write(
            &wrapper,
            "@echo off\r\necho started\r\nping -n 41 127.0.0.1\r\n",
        )
        .unwrap();
        let mut spawned = spawn_child(
            ExternalTool::AstGrep,
            wrapper.as_os_str(),
            &[],
            None,
            None,
            Stdio::null(),
        )
        .unwrap();
        // 한도 설정·편입 성공 (구조체 크기 일치)
        assert!(spawned.is_grouped());
        let stdout = spawned.child.stdout.take().unwrap();
        let (line_tx, line_rx) = mpsc::channel::<String>();
        thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .split(b'\n')
                .map_while(Result::ok)
            {
                let line = String::from_utf8_lossy(&line).trim().to_string();
                if line_tx.send(line).is_err() {
                    return;
                }
            }
        });
        // ping 출력 시작까지 대기
        loop {
            let line = line_rx.recv_timeout(CEILING).unwrap();
            if !line.is_empty() && line != "started" {
                break;
            }
        }
        let watch = Stopwatch::start();
        spawned.stop();
        // 손자 종료 시 파이프 EOF
        while line_rx.recv_timeout(CEILING).is_ok() {}
        let lap = watch.stop();
        let _ = spawned.child.wait();
        std::fs::remove_dir_all(&dir).ok();
        lap.check(lap.took, Duration::from_secs(3), CEILING);
    }
    #[cfg(windows)]
    #[test]
    fn console_probe_follows_the_spawn_flags() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        for (flags, expect) in [
            (CREATE_NO_WINDOW, "attached"),
            (DETACHED_PROCESS, "detached"),
        ] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "core::process::external::tests::console_probe_child",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RFM_CONSOLE_EXPECT", expect)
                .creation_flags(flags)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{expect}:\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "child process of console_probe_follows_the_spawn_flags"]
    fn console_probe_child() {
        let expect = std::env::var("RFM_CONSOLE_EXPECT").unwrap();
        assert_eq!(console_attached(), expect == "attached");
        // 두 플래그 경로 모두 실행 가능
        let output =
            run_external(ExternalTool::Git, &["--version".to_string()], None, None).unwrap();
        assert_eq!(output.status_code, Some(0));
        if ast_grep_program().is_ok() {
            let output = run_external(
                ExternalTool::AstGrep,
                &["--version".to_string()],
                None,
                None,
            )
            .unwrap();
            assert!(output.stdout.starts_with("ast-grep "), "{}", output.stdout);
        }
    }
}
