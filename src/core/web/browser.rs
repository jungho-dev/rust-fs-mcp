//! browser.rs
//! core::web::browser
//!
//! Short-lived headless run of an installed Chromium-based browser for pages plain requests cannot
//! read. Each run gets an empty profile, the filtering proxy, and a process tree that ends with the
//! server (core::process::tree). Dropping it kills every child at once and deletes the profile from a
//! cleanup thread. render_page reads a live page, answer_check only runs an already fetched check
//! page with all traffic refused.
//!

use super::challenge::{CAPTCHA_PAGE, DATADOME_BLOCK, detect_challenge, mark_login_wall};
use super::devtools::DevTools;
use super::fallback::Budget;
use super::gate::{Gate, Reach};
use super::http::FetchedPage;
use crate::core::process::tree::ProcessTree;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::http::HeaderMap;

// 동시 실행 상한 (배치 32개 요청의 브라우저 폭주 방지)
const MAX_RUNNING: usize = 4;
const PROFILE_PREFIX: &str = "rust-fs-mcp-browser-";
const RETIRED_SUFFIX: &str = "-old";
const STALE_PROFILE_AGE: Duration = Duration::from_secs(300);
const SAMPLE_PAUSE: Duration = Duration::from_millis(250);
const CHECK_LIMIT: Duration = Duration::from_secs(10);
// 본문 길이 변화가 멈춘 시간: 충분한 본문 / 짧거나 거부된 본문
const SETTLED_LONG: Duration = Duration::from_millis(700);
const SETTLED_SHORT: Duration = Duration::from_secs(4);
const LONG_TEXT: u64 = 200;
const PAGE_STATE: &str = "(() => { const visit = performance.getEntriesByType('navigation')[0]; const body = document.body; return { ready: document.readyState !== 'loading', url: location.href, text: body ? body.innerText.length : 0, status: visit ? visit.responseStatus : 0 }; })()";

static RUNNING: AtomicUsize = AtomicUsize::new(0);
static PROFILE_SERIAL: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
pub(super) struct BrowserPlan<'a> {
    pub(super) program: &'a Path,
    pub(super) budget: &'a Budget,
    pub(super) allow_private: bool,
    pub(super) max_bytes: u64,
}

// 1. Page runs ----------------------------------------------------------------
// 끝까지 막힌 페이지는 challenge 표지를 단 채 반환
pub(super) fn render_page(plan: BrowserPlan, url: &str) -> Result<FetchedPage, String> {
    let reach = Reach::of_page(url, plan.allow_private)?;
    let mut browser = Browser::launch(plan, reach)?;
    let opened = browser.tools.call("Page.navigate", json!({ "url": url }))?;
    if let Some(reason) = opened["errorText"].as_str() {
        return Err(format!("navigation failed: {reason}"));
    }

    let mut blocked = None;
    match watch_page(&mut browser, plan.max_bytes, &mut blocked) {
        Ok(page) => Ok(mark_login_wall(url, page)),
        // 시간 종료 전 마지막 차단 페이지
        Err(error) => blocked.ok_or(error),
    }
}
// 본문 길이가 멈출 때까지 표본 반복, 스스로 풀릴 수 있는 차단은 blocked에 두고 대기
fn watch_page(
    browser: &mut Browser,
    max_bytes: u64,
    blocked: &mut Option<FetchedPage>,
) -> Result<FetchedPage, String> {
    let mut text_length = 0;
    let mut settled_at = Instant::now();
    loop {
        browser.process.watch();
        let state = browser.tools.evaluate(PAGE_STATE)?;
        let length = state["text"].as_u64().unwrap_or(0);
        if length != text_length || state["ready"] != true {
            text_length = length;
            settled_at = Instant::now();
        }
        let status = state["status"].as_u64().unwrap_or(0) as u16;
        let readable = length >= LONG_TEXT && status < 400;
        let patience = if readable {
            SETTLED_LONG
        } else {
            SETTLED_SHORT
        };
        if settled_at.elapsed() < patience {
            thread::sleep(SAMPLE_PAUSE);
            continue;
        }
        let page = browser.read_page(&state, status, max_bytes)?;
        let waitable = page
            .challenge
            .is_some_and(|label| label != CAPTCHA_PAGE && label != DATADOME_BLOCK);
        if !waitable {
            return Ok(page);
        }
        *blocked = Some(page);
        settled_at = Instant::now();
    }
}

// 점검 페이지 스크립트가 이동하려는 주소 계산 (전송은 호출자 몫)
pub(super) fn answer_check(plan: BrowserPlan, url: &str, body: &[u8]) -> Result<String, String> {
    let budget = plan.budget.capped(CHECK_LIMIT);
    let limited = BrowserPlan {
        budget: &budget,
        ..plan
    };
    let mut browser = Browser::launch(limited, Reach::Closed)?;
    let patterns = json!({ "patterns": [{ "urlPattern": "*" }] });
    browser.tools.call("Fetch.enable", patterns)?;
    browser.tools.send("Page.navigate", json!({ "url": url }))?;

    let mut page_frame: Option<Value> = None;
    loop {
        browser.process.watch();
        let paused = browser.tools.next_paused_request()?;
        let document = paused["resourceType"] == "Document";
        let Some(frame) = &page_frame else {
            // 1) 받아 둔 점검 페이지 공급
            let answer = json!({
                "requestId": paused["requestId"],
                "responseCode": 200,
                "responseHeaders": [{ "name": "Content-Type", "value": "text/html; charset=utf-8" }],
                "body": STANDARD.encode(body),
            });
            browser.tools.send("Fetch.fulfillRequest", answer)?;
            page_frame = Some(paused["frameId"].clone());
            continue;
        };

        // 2) 같은 프레임의 다음 문서 요청
        if document && paused["frameId"] == *frame {
            let request = &paused["request"];
            if request["method"] != "GET" {
                return Err("the check answers with a form post, which is not replayed".to_string());
            }
            return request["url"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "the check gave no address".to_string());
        }
        let refusal = json!({ "requestId": paused["requestId"], "errorReason": "BlockedByClient" });
        browser.tools.send("Fetch.failRequest", refusal)?;
    }
}

// 2. Browser lifecycle --------------------------------------------------------
struct Browser {
    tools: DevTools,
    // 필드 순서대로 정리: 종료 명령 후 프록시
    process: BrowserProcess,
    _gate: Gate,
}
impl Browser {
    fn launch(plan: BrowserPlan, reach: Reach) -> Result<Self, String> {
        let slot = RunSlot::take(plan.budget)?;
        let gate = Gate::open(reach)?;
        let mut process = BrowserProcess::start(plan.program, gate.port(), slot)?;
        let (port, path) = process.wait_debug_address(plan.budget)?;
        let max_message = (plan.max_bytes as usize)
            .saturating_mul(6)
            .saturating_add(1024 * 1024);
        let mut tools = DevTools::connect(port, &path, plan.budget, max_message)?;
        tools.call("Browser.setDownloadBehavior", json!({ "behavior": "deny" }))?;
        Ok(Self {
            tools,
            process,
            _gate: gate,
        })
    }
    fn read_page(
        &mut self,
        state: &Value,
        status: u16,
        max_bytes: u64,
    ) -> Result<FetchedPage, String> {
        let final_url = state["url"].as_str().unwrap_or_default().to_string();
        if !final_url.starts_with("http") {
            return Err("the browser could not load the page".to_string());
        }
        let script = format!(
            "(() => {{ const html = document.documentElement.outerHTML; return html.length > {max_bytes} ? null : html; }})()"
        );
        let html = self.tools.evaluate(&script)?;
        let html = html
            .as_str()
            .filter(|html| html.len() as u64 <= max_bytes)
            .ok_or_else(|| format!("rendered page is over maxBytes {max_bytes}"))?;
        let challenge = detect_challenge(status, &HeaderMap::new(), html.as_bytes());
        Ok(FetchedPage {
            status: if status == 0 { 200 } else { status },
            content_type: "text/html; charset=utf-8".to_string(),
            body: html.as_bytes().to_vec(),
            final_url,
            challenge,
        })
    }
}

struct RunSlot;
impl RunSlot {
    fn take(budget: &Budget) -> Result<Self, String> {
        loop {
            let taken = RUNNING.try_update(Ordering::AcqRel, Ordering::Relaxed, |running| {
                (running < MAX_RUNNING).then_some(running + 1)
            });
            if taken.is_ok() {
                return Ok(Self);
            }
            budget.remaining()?;
            thread::sleep(Duration::from_millis(50));
        }
    }
}
impl Drop for RunSlot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

// 살아 있는 실행 하나. drop은 종료를 즉시 명령하고 뒷정리는 별도 스레드에 넘긴다.
struct BrowserProcess {
    run: Option<ProcessRun>,
    // 종료 명령까지만 점유 (사라지는 데 걸리는 시간은 제외)
    _slot: RunSlot,
}
struct ProcessRun {
    tree: ProcessTree,
    profile: PathBuf,
}
impl ProcessRun {
    fn clear_remains(mut self) {
        if let Err(error) = self.tree.child.wait() {
            eprintln!("[rust-fs-mcp] web browser exit could not be confirmed: {error}");
        }
        remove_profile(&self.profile);
    }
}
impl BrowserProcess {
    fn start(program: &Path, proxy_port: u16, slot: RunSlot) -> Result<Self, String> {
        // 1) 빈 프로필
        let temp_folder = std::env::temp_dir();
        remove_stale_profiles(&temp_folder, STALE_PROFILE_AGE);
        let profile = temp_folder.join(format!(
            "{PROFILE_PREFIX}{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
            PROFILE_SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&profile)
            .map_err(|error| format!("browser profile could not be created: {error}"))?;

        // 2) 창 없는 실행
        // - do-not-de-elevate 없으면 관리자 권한 실행이 작업 개체 밖에서 다시 시작됨
        let mut command = Command::new(program);
        command
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("--proxy-server=http://127.0.0.1:{proxy_port}"))
            .args([
                "--headless=new",
                "--do-not-de-elevate",
                "--disable-gpu",
                "--remote-debugging-port=0",
                "--proxy-bypass-list=<-loopback>",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-extensions",
                "--disable-sync",
                "--mute-audio",
                "--lang=en-US",
                "--window-size=1920,1032",
                "--screen-info={1920x1080}",
                "--disable-blink-features=AutomationControlled",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(major) = installed_major(program) {
            command.arg(format!("--user-agent=Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"));
        }
        command.arg("about:blank");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let tree = match ProcessTree::start(&mut command, None, false) {
            Ok(tree) => tree,
            Err(error) => {
                remove_profile(&profile);
                return Err(format!("browser could not start: {error}"));
            }
        };

        // 3) 묶지 못한 실행은 drop이 종료
        let is_grouped = tree.is_grouped();
        let process = Self {
            run: Some(ProcessRun { tree, profile }),
            _slot: slot,
        };
        if !is_grouped {
            return Err("browser children could not be bound to a job".to_string());
        }
        Ok(process)
    }
    // 서버 강제 종료 대비 감시 (Unix)
    fn watch(&mut self) {
        if let Some(run) = &mut self.run {
            run.tree.watch();
        }
    }
    fn wait_debug_address(&mut self, budget: &Budget) -> Result<(u16, String), String> {
        let run = self.run.as_mut().ok_or("browser already ended")?;
        let port_file = run.profile.join("DevToolsActivePort");
        loop {
            let written = fs::read_to_string(&port_file).unwrap_or_default();
            let address = written
                .split_once('\n')
                .and_then(|(port, path)| Some((port.trim().parse::<u16>().ok()?, path.trim())));
            if let Some((port, path)) = address.filter(|(_, path)| !path.is_empty()) {
                return Ok((port, path.to_string()));
            }
            if let Ok(Some(status)) = run.tree.child.try_wait() {
                return Err(format!("browser ended at start ({status})"));
            }
            budget.remaining()?;
            thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for BrowserProcess {
    fn drop(&mut self) {
        let Some(mut run) = self.run.take() else {
            return;
        };
        run.tree.order_exit();

        // 바쁜 PC에서는 종료에 수십 초까지 걸려 응답은 기다리지 않음
        let cleaner = thread::Builder::new()
            .name("web-browser-cleanup".to_string())
            .spawn(move || run.clear_remains());
        if let Err(error) = cleaner {
            eprintln!("[rust-fs-mcp] web browser cleanup could not start: {error}");
        }
    }
}

// 3. Profile folders ----------------------------------------------------------
// 종료 중인 자식 프로세스의 파일 잠금 해제 대기
fn remove_profile(profile: &Path) {
    let started = Instant::now();
    loop {
        match fs::remove_dir_all(profile) {
            Ok(()) => return,
            Err(_) if !profile.exists() => return,
            Err(_) if started.elapsed() < Duration::from_secs(60) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                eprintln!("[rust-fs-mcp] web browser profile was not deleted: {error}");
                return;
            }
        }
    }
}
// 정리 전에 서버가 끝나 남은 프로필. 사용 중인 폴더는 이름을 바꿀 수 없어 건너뛴다.
fn remove_stale_profiles(temp_folder: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(temp_folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let idle = entry.metadata().is_ok_and(|details| {
            let age = details.modified().ok().and_then(|time| time.elapsed().ok());
            details.is_dir() && age.is_some_and(|age| age > max_age)
        });
        if !name.starts_with(PROFILE_PREFIX) || !idle {
            continue;
        }
        let retired = temp_folder.join(format!("{name}{RETIRED_SUFFIX}"));
        let unused = name.ends_with(RETIRED_SUFFIX) || fs::rename(entry.path(), &retired).is_ok();
        let folder = if name.ends_with(RETIRED_SUFFIX) {
            entry.path()
        } else {
            retired
        };
        if unused && let Err(error) = fs::remove_dir_all(folder) {
            eprintln!("[rust-fs-mcp] old web browser profile was not deleted: {error}");
        }
    }
}

// 4. Discovery ----------------------------------------------------------------
// Windows 업데이트 구조인 실행 파일 옆 버전 폴더 이름의 메이저
fn installed_major(program: &Path) -> Option<u32> {
    fs::read_dir(program.parent()?)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let parts: Vec<u32> = name.split('.').flat_map(str::parse).collect();
            (parts.len() == 4).then(|| parts[0])
        })
        .max()
}
#[cfg(windows)]
pub(super) fn find_browser() -> Option<PathBuf> {
    ["chrome.exe", "chromium.exe", "brave.exe", "vivaldi.exe"]
        .into_iter()
        .flat_map(app_paths::registered_programs)
        .find(|program| program.is_file())
}
#[cfg(not(windows))]
pub(super) fn find_browser() -> Option<PathBuf> {
    let folders = std::env::var_os("PATH")?;
    [
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave-browser",
    ]
    .into_iter()
    .flat_map(|name| std::env::split_paths(&folders).map(move |folder| folder.join(name)))
    .find(|program| program.is_file())
}

// 설치 프로그램 등록 경로 (App Paths)
#[cfg(windows)]
mod app_paths {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::ptr;

    // 사용자 등록, 컴퓨터 등록 순서
    const ROOT_KEYS: [u32; 2] = [0x8000_0001, 0x8000_0002];
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            root: *mut c_void,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    pub(super) fn registered_programs(name: &str) -> Vec<PathBuf> {
        let sub_key = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{name}");
        ROOT_KEYS
            .into_iter()
            .filter_map(|root| read_default_value(root, &sub_key))
            .map(|text| PathBuf::from(text.trim_matches('"')))
            .collect()
    }
    fn read_default_value(root: u32, sub_key: &str) -> Option<String> {
        let sub_key: Vec<u16> = sub_key.encode_utf16().chain([0]).collect();
        let mut text = [0u16; 1024];
        let mut size = size_of_val(&text) as u32;
        // SAFETY: NUL 종료 키, 크기를 알린 버퍼, 미리 정의된 루트 키(부호 확장)
        let status = unsafe {
            RegGetValueW(
                ptr::without_provenance_mut(root as i32 as isize as usize),
                sub_key.as_ptr(),
                ptr::null(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                text.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        let length = (size as usize / 2).checked_sub(1)?;
        (status == 0).then(|| {
            OsString::from_wide(text.get(..length).unwrap_or_default())
                .to_string_lossy()
                .into_owned()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!(
            "rust-fs-mcp-web-test-{name}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&folder).unwrap();
        folder
    }
    fn launch_error(program: &Path) -> String {
        let budget = Budget::start(60_000);
        let plan = BrowserPlan {
            program,
            budget: &budget,
            allow_private: false,
            max_bytes: 1024,
        };
        render_page(plan, "http://127.0.0.1:9/").unwrap_err()
    }

    #[test]
    fn unusable_program_is_reported() {
        let error = launch_error(Path::new("no-such-browser.exe"));
        assert!(error.contains("could not start"), "{error}");
        #[cfg(windows)]
        {
            let error = launch_error(Path::new(r"C:\Windows\System32\whoami.exe"));
            assert!(error.contains("ended at start"), "{error}");
        }
    }
    #[test]
    fn stale_profiles_go_and_other_folders_stay() {
        let folder = scratch_folder("stale");
        let ours = folder.join(format!("{PROFILE_PREFIX}1-2-3"));
        let retired = folder.join(format!("{PROFILE_PREFIX}1-2-4{RETIRED_SUFFIX}"));
        let other = folder.join("someone-else");
        for profile in [&ours, &retired, &other] {
            fs::create_dir_all(profile.join("Default")).unwrap();
        }
        remove_stale_profiles(&folder, STALE_PROFILE_AGE);
        assert!(ours.exists() && retired.exists());

        // 사용 중인 프로필은 이름을 바꿀 수 없어 유지 (Windows)
        #[cfg(windows)]
        {
            let held = fs::File::create(ours.join("lockfile")).unwrap();
            thread::sleep(Duration::from_millis(20));
            remove_stale_profiles(&folder, Duration::ZERO);
            assert!(ours.join("lockfile").exists());
            drop(held);
        }
        thread::sleep(Duration::from_millis(20));
        remove_stale_profiles(&folder, Duration::ZERO);
        assert!(!ours.exists() && !retired.exists());
        assert!(other.exists());
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn installed_major_reads_version_folders_only() {
        let folder = scratch_folder("major");
        for name in ["99.0.1.2", "148.0.7778.97", "locales", "200.1"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        assert_eq!(installed_major(&folder.join("chrome.exe")), Some(148));
        assert_eq!(installed_major(&folder.join("locales").join("x")), None);
        fs::remove_dir_all(&folder).unwrap();
    }
}
