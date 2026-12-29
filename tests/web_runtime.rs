//! web_runtime.rs
//!
//! End-to-end stdio server checks for the web tools: loopback fetch-page-text, download-url-to-file,
//! read-whole-files isUrl, default Chrome149 profile headers, bare-403 identity retry, SSRF rejection,
//! invalid search engine, the [web] transport="ureq" config fallback, and the rule that an error,
//! empty, garbled, late, or cancelled response is never reported as a success.
//!

use disk_watch::DiskWatch;
use loopback::accept_client;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stopwatch::Stopwatch;

#[path = "support/disk_watch.rs"]
mod disk_watch;
#[path = "../src/core/call/budget/loopback.rs"]
mod loopback;
#[path = "../src/core/call/budget/stopwatch.rs"]
mod stopwatch;

// 1. Expected header values ---------------------------------------------------
#[cfg(feature = "web-wreq")]
const CHROME149_UA: &str = "mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/149.0.0.0 safari/537.36";
#[cfg(feature = "web-wreq")]
const CHROME148_UA: &str = "mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/148.0.0.0 safari/537.36";
// 결국 일어나야 하는 일의 대기 한도
const WAIT: Duration = Duration::from_secs(60);
// 느린 장비의 상한, 가짜 서버가 멈추는 시간보다 짧음
const CEILING: Duration = Duration::from_secs(20);
const PAUSE: Duration = Duration::from_secs(40);
const LEGACY_UREQ_UA: &str = "mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/126.0.0.0 safari/537.36";
const LEGACY_UREQ_SEC_CH_UA: &str =
    "\"not/a)brand\";v=\"8\", \"chromium\";v=\"126\", \"google chrome\";v=\"126\"";

// 2. Stdio MCP server harness -------------------------------------------------
fn server_bin() -> PathBuf {
    std::env::var_os("RUST_FS_MCP_BIN")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_rust-fs-mcp")),
            PathBuf::from,
        )
}
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}
impl Server {
    fn start() -> Self {
        Self::start_with_config(None)
    }
    fn start_with_config(config: Option<&Path>) -> Self {
        Self::start_with_env(config, &[])
    }
    fn start_with_env(config: Option<&Path>, env: &[(&str, &str)]) -> Self {
        let binary = server_bin();
        let mut command = Command::new(&binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .envs(env.iter().copied());
        match config {
            Some(path) => command.env("RUST_FS_MCP_CONFIG", path),
            None => command.env("RUST_FS_MCP_CONFIG", "none"),
        };
        let mut child = command
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {}: {error}", binary.display()));
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = child.stdout.take().expect("server stdout");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            lines,
            next_id: 1,
        };
        let init = server.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "web-runtime-test", "version": "1" }
            }),
            WAIT,
        );
        assert!(
            init.is_some(),
            "initialize did not answer for {}",
            binary.display()
        );
        server.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        println!("SERVER_BIN={}", binary.display());
        server
    }
    fn send(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .expect("write request");
        self.stdin.flush().expect("flush request");
    }
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }
    fn wait_response(&mut self, id: u64, wait: Duration) -> Option<Value> {
        let deadline = Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(remaining).ok()?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["id"] == json!(id) {
                return Some(message);
            }
        }
    }
    fn request(&mut self, method: &str, params: Value, wait: Duration) -> Option<Value> {
        let id = self.send_request(method, params);
        self.wait_response(id, wait)
    }
    fn call(&mut self, tool: &str, arguments: Value, wait: Duration) -> Value {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
            wait,
        )
        .unwrap_or_else(|| panic!("no {tool} response within {wait:?}"))
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// 3. Response and header helpers ----------------------------------------------
fn is_error(response: &Value) -> bool {
    response["result"]["isError"].as_bool() == Some(true)
}
fn result_text(response: &Value) -> String {
    response["result"]["structuredContent"]["data"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}
fn header_value<'a>(lower_request: &'a str, name: &str) -> &'a str {
    let prefix = format!("{}:", name.to_ascii_lowercase());
    lower_request
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
        .unwrap_or_else(|| panic!("missing header {name} in request:\n{lower_request}"))
}
fn header_count(lower_request: &str, name: &str) -> usize {
    let prefix = format!("{}:", name.to_ascii_lowercase());
    lower_request
        .lines()
        .filter(|line| line.starts_with(&prefix))
        .count()
}

// 4. Loopback HTTP fixture ----------------------------------------------------
enum Reply {
    Text {
        status: &'static str,
        content_type: &'static str,
        body: &'static str,
    },
    Redirect {
        location: String,
    },
    Raw(Vec<u8>),
}
fn encode_reply(reply: &Reply) -> Vec<u8> {
    match reply {
        Reply::Text {
            status,
            content_type,
            body,
        } => format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
        Reply::Redirect { location } => format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes(),
        Reply::Raw(bytes) => bytes.clone(),
    }
}
fn read_request(stream: &mut TcpStream) -> String {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buffer).to_string()
}
fn drain_close(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut chunk = [0u8; 1024];
    while matches!(stream.read(&mut chunk), Ok(read) if read > 0) {}
}
fn serve_loopback(
    max_requests: usize,
    replies: Vec<Reply>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let mut requests: Vec<String> = Vec::new();
        let started = Instant::now();
        let mut idle_since: Option<Instant> = None;
        while requests.len() < max_requests {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    idle_since = None;
                    let index = requests.len();
                    let request = read_request(&mut stream);
                    let reply = replies
                        .get(index)
                        .or(replies.last())
                        .expect("loopback reply");
                    requests.push(request);
                    let response = encode_reply(reply);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                    drain_close(&mut stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if started.elapsed() > WAIT {
                        break;
                    }
                    if !requests.is_empty() {
                        let idle = *idle_since.get_or_insert_with(Instant::now);
                        if idle.elapsed() > Duration::from_secs(5) {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        requests
    });
    (url, handle)
}
fn assert_no_pending_connection(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Ok((_, addr)) => panic!("unexpected connection from {addr}"),
        Err(error) => panic!("listener check failed: {error}"),
    }
}

// 5. Temp fixture directory ---------------------------------------------------
struct TempDir {
    root: PathBuf,
}
impl TempDir {
    fn new(label: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rust-fs-mcp-web-runtime-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }
    fn path(&self) -> &Path {
        &self.root
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.root) {
            eprintln!("cleanup failed for {}: {error}", self.root.display());
        }
    }
}

// 6. Loopback tool cases ------------------------------------------------------
#[test]
fn web_fetch_reads_loopback_response() {
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "text/plain",
            body: "fetch loopback ok",
        }],
    );
    let mut mcp = Server::start();
    let started = Instant::now();
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": url, "dump": "text" }),
        WAIT,
    );
    let elapsed = started.elapsed();
    let requests = server.join().unwrap();
    println!("LOOPBACK_WEB_FETCH_MS={}", elapsed.as_millis());
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("fetch loopback ok"), "{text}");
    assert!(text.contains(&url), "{text}");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET / HTTP/1.1"), "{}", requests[0]);
}
#[test]
fn download_to_file_writes_loopback_response() {
    let dir = TempDir::new("download");
    let destination = dir.path().join("loopback.bin");
    let body = "download loopback payload\n";
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "application/octet-stream",
            body,
        }],
    );
    let mut mcp = Server::start();
    let started = Instant::now();
    let response = mcp.call(
        "download-url-to-file",
        json!({ "items": [{ "url": url, "path": destination.display().to_string() }] }),
        WAIT,
    );
    let elapsed = started.elapsed();
    let requests = server.join().unwrap();
    println!("LOOPBACK_DOWNLOAD_MS={}", elapsed.as_millis());
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("Downloaded"), "{text}");
    assert!(text.contains(&destination.display().to_string()), "{text}");
    assert_eq!(fs::read_to_string(&destination).unwrap(), body);
    assert_eq!(requests.len(), 1);
}
#[test]
fn file_read_isurl_reads_loopback_response() {
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "text/html; charset=utf-8",
            body: "<html><body><h1>URL read ok</h1><p>loopback</p></body></html>",
        }],
    );
    let mut mcp = Server::start();
    let started = Instant::now();
    let response = mcp.call(
        "read-whole-files",
        json!({ "items": [{ "path": url, "isUrl": true }] }),
        WAIT,
    );
    let elapsed = started.elapsed();
    let requests = server.join().unwrap();
    println!("LOOPBACK_ISURL_MS={}", elapsed.as_millis());
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("URL read ok"), "{text}");
    assert!(text.contains(&url), "{text}");
    assert_eq!(requests.len(), 1);
}

// 7. Profile, retry, and SSRF cases -------------------------------------------
#[cfg(feature = "web-wreq")]
#[test]
fn default_transport_sends_chrome149_profile_headers() {
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "text/plain",
            body: "headers ok",
        }],
    );
    let mut mcp = Server::start();
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": url, "dump": "text" }),
        WAIT,
    );
    let requests = server.join().unwrap();
    assert!(!is_error(&response), "{response}");
    assert_eq!(requests.len(), 1);
    let request = requests[0].to_ascii_lowercase();
    println!("CHROME149_REQUEST_HEADERS_START\n{request}CHROME149_REQUEST_HEADERS_END");
    assert_eq!(header_count(&request, "user-agent"), 1, "{request}");
    let user_agent = header_value(&request, "user-agent");
    assert!(user_agent.contains("chrome/149.0.0.0"), "{user_agent}");
    assert_eq!(user_agent, CHROME149_UA);
    let sec_ch_ua = header_value(&request, "sec-ch-ua");
    assert!(
        sec_ch_ua.contains("\"google chrome\";v=\"149\""),
        "{sec_ch_ua}"
    );
    assert!(sec_ch_ua.contains("\"chromium\";v=\"149\""), "{sec_ch_ua}");
    assert!(!sec_ch_ua.contains("v=\"126\""), "{sec_ch_ua}");
    assert_eq!(header_value(&request, "sec-ch-ua-mobile"), "?0");
    assert_eq!(header_value(&request, "sec-ch-ua-platform"), "\"windows\"");
    assert_eq!(header_value(&request, "accept-language"), "en-us,en;q=0.9");
    assert_eq!(
        header_value(&request, "accept-encoding"),
        "gzip, deflate, br, zstd"
    );
    assert_eq!(header_value(&request, "upgrade-insecure-requests"), "1");
    assert_eq!(header_value(&request, "sec-fetch-site"), "none");
    assert_eq!(header_value(&request, "sec-fetch-mode"), "navigate");
    assert_eq!(header_value(&request, "sec-fetch-dest"), "document");
    assert_eq!(header_value(&request, "sec-fetch-user"), "?1");
    assert_eq!(header_value(&request, "priority"), "u=0, i");
    assert!(
        header_value(&request, "accept")
            .starts_with("text/html,application/xhtml+xml,application/xml;q=0.9"),
        "{request}"
    );
    assert!(!request.contains("chrome/126"), "{request}");
}
#[cfg(feature = "web-wreq")]
#[test]
fn bare_403_retries_once_with_alternate_profile() {
    let (url, server) = serve_loopback(
        2,
        vec![
            Reply::Text {
                status: "403 Forbidden",
                content_type: "text/html",
                body: "Access denied",
            },
            Reply::Text {
                status: "200 OK",
                content_type: "text/plain",
                body: "retry accepted",
            },
        ],
    );
    let mut mcp = Server::start();
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": url, "dump": "text", "fallback": false }),
        WAIT,
    );
    let requests = server.join().unwrap();
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("retry accepted"), "{text}");
    assert_eq!(requests.len(), 2, "{requests:?}");
    let first = requests[0].to_ascii_lowercase();
    let retry = requests[1].to_ascii_lowercase();
    println!(
        "RETRY_UA_FIRST={}\nRETRY_UA_SECOND={}",
        header_value(&first, "user-agent"),
        header_value(&retry, "user-agent")
    );
    assert!(
        header_value(&first, "user-agent").contains("chrome/149.0.0.0"),
        "{first}"
    );
    assert_eq!(header_value(&first, "user-agent"), CHROME149_UA);
    assert!(
        header_value(&first, "sec-ch-ua").contains("v=\"149\""),
        "{first}"
    );
    assert_eq!(header_value(&retry, "user-agent"), CHROME148_UA);
    let retry_hint = header_value(&retry, "sec-ch-ua");
    assert!(retry_hint.contains("v=\"148\""), "{retry_hint}");
    assert!(!retry_hint.contains("v=\"149\""), "{retry_hint}");
    assert_eq!(header_value(&retry, "sec-ch-ua-platform"), "\"windows\"");
}
#[test]
fn private_addresses_are_rejected() {
    let mut mcp = Server::start();
    let direct = mcp.call(
        "fetch-page-text",
        json!({ "url": "http://169.254.169.254/latest/meta-data/", "fallback": false }),
        WAIT,
    );
    assert!(is_error(&direct), "{direct}");
    let direct_text = result_text(&direct);
    assert!(
        direct_text.contains("Blocked non-public address 169.254.169.254"),
        "{direct_text}"
    );

    let (redirect_url, redirect_server) = serve_loopback(
        1,
        vec![Reply::Redirect {
            location: "http://10.255.255.1/secret".to_string(),
        }],
    );
    let redirected = mcp.call(
        "fetch-page-text",
        json!({ "url": redirect_url, "fallback": false }),
        WAIT,
    );
    let requests = redirect_server.join().unwrap();
    assert!(is_error(&redirected), "{redirected}");
    let redirected_text = result_text(&redirected);
    assert!(
        redirected_text.contains("Blocked non-public address 10.255.255.1"),
        "{redirected_text}"
    );
    assert_eq!(requests.len(), 1, "{requests:?}");

    let is_url = mcp.call(
        "read-whole-files",
        json!({ "items": [{ "path": "http://192.168.1.1/private", "isUrl": true }] }),
        WAIT,
    );
    assert!(is_error(&is_url), "{is_url}");
    let is_url_text = result_text(&is_url);
    assert!(
        is_url_text.contains("Blocked non-public address 192.168.1.1"),
        "{is_url_text}"
    );

    let dir = TempDir::new("blocked-download");
    let destination = dir.path().join("blocked.bin");
    let download = mcp.call(
        "download-url-to-file",
        json!({ "items": [{ "url": "http://10.0.0.1/file", "path": destination.display().to_string() }] }),
        WAIT,
    );
    assert!(is_error(&download), "{download}");
    let download_text = result_text(&download);
    assert!(
        download_text.contains("Blocked non-public address 10.0.0.1"),
        "{download_text}"
    );
    assert!(!destination.exists(), "{}", destination.display());
}

#[test]
fn direct_differential_url_is_rejected_before_connecting() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let addr = target.local_addr().unwrap();
    let mut mcp = Server::start();
    for url in [
        format!("http://{addr}\\@example.com/"),
        format!("http://{addr}/a b"),
    ] {
        let response = mcp.call(
            "fetch-page-text",
            json!({ "url": url, "fallback": false }),
            WAIT,
        );
        assert!(is_error(&response), "{url}: {response}");
        let text = result_text(&response);
        assert!(text.contains("Invalid URL"), "{url}: {text}");
        assert_no_pending_connection(&target);
    }
}
#[test]
fn redirect_differential_url_is_rejected_before_connecting() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let target_port = target.local_addr().unwrap().port();
    let location = format!("http://127.0.0.1:{target_port}\\@example.com/");
    let (url, server) = serve_loopback(1, vec![Reply::Redirect { location }]);
    let mut mcp = Server::start();
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": url, "fallback": false }),
        WAIT,
    );
    let requests = server.join().unwrap();
    assert!(is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("Invalid URL"), "{text}");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_no_pending_connection(&target);
}
#[test]
fn mixed_case_localhost_loopback_still_works() {
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "text/plain",
            body: "mixed-case loopback ok",
        }],
    );
    let port = url
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let localhost_url = format!("http://LOCALHOST:{port}/ok");
    let mut mcp = Server::start();
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": localhost_url, "dump": "text" }),
        WAIT,
    );
    let requests = server.join().unwrap();
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("mixed-case loopback ok"), "{text}");
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = requests[0].to_ascii_lowercase();
    assert!(
        request.contains(&format!("host: localhost:{port}")),
        "{request}"
    );
}

// 8. Search validation and config fallback ------------------------------------
#[test]
fn invalid_search_engine_is_rejected() {
    let mut mcp = Server::start();
    let invalid = mcp.call(
        "search-web",
        json!({ "query": "rust programming language", "engine": "altavista" }),
        WAIT,
    );
    assert!(is_error(&invalid), "{invalid}");
    let text = result_text(&invalid);
    assert!(text.contains("Unknown engine 'altavista'"), "{text}");
    assert!(
        text.contains("(use auto|google|duckduckgo|yandex|seznam)"),
        "{text}"
    );
}
#[test]
fn ureq_config_transport_falls_back_to_legacy_client() {
    let dir = TempDir::new("ureq-config");
    let config = dir.path().join("config.toml");
    fs::write(&config, "[web]\ntransport = \"ureq\"\n").unwrap();
    let (url, server) = serve_loopback(
        1,
        vec![Reply::Text {
            status: "200 OK",
            content_type: "text/plain",
            body: "ureq loopback ok",
        }],
    );
    let mut mcp = Server::start_with_config(Some(&config));
    let response = mcp.call(
        "fetch-page-text",
        json!({ "url": url, "dump": "text" }),
        WAIT,
    );
    let requests = server.join().unwrap();
    assert!(!is_error(&response), "{response}");
    let text = result_text(&response);
    assert!(text.contains("ureq loopback ok"), "{text}");
    assert_eq!(requests.len(), 1);
    let request = requests[0].to_ascii_lowercase();
    println!("LEGACY_UREQ_REQUEST_HEADERS_START\n{request}LEGACY_UREQ_REQUEST_HEADERS_END");
    assert_eq!(header_count(&request, "user-agent"), 1, "{request}");
    assert_eq!(header_value(&request, "user-agent"), LEGACY_UREQ_UA);
    assert_eq!(header_value(&request, "sec-ch-ua"), LEGACY_UREQ_SEC_CH_UA);
    assert_eq!(header_value(&request, "sec-ch-ua-mobile"), "?0");
    assert_eq!(header_value(&request, "sec-ch-ua-platform"), "\"windows\"");
    assert_eq!(header_value(&request, "accept-language"), "en-us,en;q=0.9");
    assert_eq!(header_value(&request, "upgrade-insecure-requests"), "1");
    assert_eq!(header_value(&request, "sec-fetch-dest"), "document");
    assert_eq!(header_value(&request, "sec-fetch-mode"), "navigate");
    assert_eq!(header_value(&request, "sec-fetch-site"), "none");
    assert_eq!(header_value(&request, "sec-fetch-user"), "?1");
    assert!(
        header_value(&request, "accept")
            .starts_with("text/html,application/xhtml+xml,application/xml;q=0.9"),
        "{request}"
    );
}

// 7. Responses that must not pass as a success --------------------------------
// "한글" (EUC-KR)
const HANGUL: &[u8] = &[0xC7, 0xD1, 0xB1, 0xDB];
const GZIP_BODY: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 75, 175, 202, 44, 80, 200, 201, 207, 47, 72, 74, 76, 206,
    86, 200, 207, 6, 0, 27, 191, 202, 113, 16, 0, 0, 0,
];

// 헤더 줄과 원시 바이트 본문
fn raw(status: &str, headers: &str, body: &[u8]) -> Reply {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    Reply::Raw(bytes)
}
fn page(content_type: &str, body: &[u8]) -> Reply {
    raw("200 OK", &format!("Content-Type: {content_type}\r\n"), body)
}
// 10바이트 중 4바이트만 먼저 보내고 `PAUSE` 뒤 나머지를 보내는 서버
struct PausedServer {
    url: String,
    // 앞부분 송신 완료 시각
    head_sent: Receiver<Instant>,
    // 나머지를 보내기 전에 끊긴 연결
    left_early: thread::JoinHandle<bool>,
}
fn serve_paused() -> PausedServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (head_tx, head_sent) = mpsc::channel();
    let left_early = thread::spawn(move || {
        let mut stream = accept_client(&listener).expect("no client connected");
        read_request(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nlate";
        let _ = stream.write_all(head.as_bytes());
        let _ = head_tx.send(Instant::now());
        stream.set_read_timeout(Some(PAUSE)).unwrap();
        let end = stream.read(&mut [0u8; 16]);
        // 종료, 재설정, 중단 모두 끊긴 연결, 시한만 남아 있는 연결
        let left_early = match end {
            Ok(read) => read == 0,
            Err(error) => !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
        };
        let _ = stream.write_all(b" body.");
        drain_close(&mut stream);
        left_early
    });
    PausedServer {
        url,
        head_sent,
        left_early,
    }
}
fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
fn call_text(mcp: &mut Server, tool: &str, arguments: Value) -> (bool, String) {
    let response = mcp.call(tool, arguments, WAIT);
    (is_error(&response), result_text(&response))
}
fn ureq_config(dir: &Path) -> PathBuf {
    let config = dir.join("ureq.toml");
    fs::write(&config, "[web]\ntransport = \"ureq\"\n").unwrap();
    config
}

#[test]
fn rejected_responses_never_replace_a_file() {
    let dir = TempDir::new("rejected");
    let target = dir.path().join("good.txt");
    let html = "Content-Type: text/html\r\n";
    let challenge = b"<title>Just a moment...</title><script>window._cf_chl_opt={}</script>";
    let cases = [
        (raw("404 Not Found", html, b"<h1>missing</h1>"), "HTTP 404"),
        (raw("500 Internal Server Error", html, b"boom"), "HTTP 500"),
        (
            raw(
                "403 Forbidden",
                "cf-mitigated: challenge\r\nContent-Type: text/html\r\n",
                b"Just a moment...",
            ),
            "Cloudflare JS challenge",
        ),
        (raw("200 OK", html, challenge), "Cloudflare JS challenge"),
        (raw("302 Found", "", b""), "HTTP 302"),
        (raw("200 OK", html, b""), "empty body"),
    ];
    let mut mcp = Server::start();
    for (reply, expected) in cases {
        fs::write(&target, "good content").unwrap();
        let (url, server) = serve_loopback(1, vec![reply]);
        let (failed, text) = call_text(
            &mut mcp,
            "download-url-to-file",
            json!({ "items": [{ "url": url, "path": target.display().to_string(), "overwrite": true }] }),
        );
        server.join().unwrap();
        assert!(failed, "{expected}: {text}");
        assert!(text.contains(expected), "{expected}: {text}");
        assert_eq!(fs::read(&target).unwrap(), b"good content", "{expected}");
        assert_eq!(file_names(dir.path()), ["good.txt"], "{expected}");
    }
}
#[test]
fn cancelled_download_leaves_the_file() {
    let dir = TempDir::new("cancelled");
    let config = ureq_config(dir.path());
    for config in [None, Some(config.as_path())] {
        let target = dir.path().join("good.txt");
        fs::write(&target, "good content").unwrap();
        let server = serve_paused();
        let mut mcp = Server::start_with_config(config);
        let id = mcp.send_request(
            "tools/call",
            json!({ "name": "download-url-to-file", "arguments": {
                "items": [{ "url": server.url, "path": target.display().to_string(), "overwrite": true }]
            }}),
        );
        // 임시 파일까지 만든 내려받기
        server.head_sent.recv_timeout(WAIT).unwrap();
        let give_up_at = Instant::now() + CEILING;
        while file_names(dir.path()).len() < 3 {
            assert!(Instant::now() < give_up_at, "download must be running");
            thread::sleep(Duration::from_millis(5));
        }
        let disk = DiskWatch::start(dir.path());
        let watch = Stopwatch::start();
        mcp.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id }
        }));
        while file_names(dir.path()).len() > 2 && watch.started.elapsed() < CEILING {
            thread::sleep(Duration::from_millis(5));
        }
        let lap = watch.stop();
        assert_eq!(file_names(dir.path()), ["good.txt", "ureq.toml"]);
        lap.check(lap.took, Duration::from_millis(500) + disk.stop(), CEILING);
        assert!(server.left_early.join().unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"good content");
    }
}
#[test]
fn timed_out_download_names_timeout_and_leaves_the_file() {
    let dir = TempDir::new("timed-out");
    let config = ureq_config(dir.path());
    for config in [None, Some(config.as_path())] {
        let target = dir.path().join("good.txt");
        fs::write(&target, "good content").unwrap();
        let mut mcp = Server::start_with_config(config);
        // 느린 장비에서 응답이 시작되기 전에 지난 기한은 더 길게 재구성
        let mut was_downloading = false;
        for timeout_ms in [400, 2_000, 10_000] {
            let server = serve_paused();
            let disk = DiskWatch::start(dir.path());
            let watch = Stopwatch::start();
            let deadline = watch.started + Duration::from_millis(timeout_ms);
            let (failed, text) = call_text(
                &mut mcp,
                "download-url-to-file",
                json!({ "timeoutMs": timeout_ms, "items": [
                    { "url": server.url, "path": target.display().to_string(), "overwrite": true }
                ]}),
            );
            let lap = watch.stop();
            assert!(failed, "{text}");
            assert!(text.contains("timeoutMs"), "{text}");
            assert_eq!(fs::read(&target).unwrap(), b"good content");
            assert_eq!(file_names(dir.path()), ["good.txt", "ureq.toml"]);
            // 응답 전 임시 파일 정리
            let limit = Duration::from_millis(timeout_ms + 800) + disk.stop();
            lap.check(lap.took, limit, CEILING);
            if server.head_sent.try_recv().is_ok_and(|at| at < deadline) {
                assert!(server.left_early.join().unwrap());
                was_downloading = true;
                break;
            }
        }
        assert!(was_downloading, "no response started in time");
    }
}
#[test]
fn hard_ceiling_error_does_not_advise_a_larger_limit() {
    let dir = TempDir::new("ceiling");
    let target = dir.path().join("big.bin").display().to_string();
    let reply =
        b"HTTP/1.1 200 OK\r\nContent-Length: 200000001\r\nConnection: close\r\n\r\nstart".to_vec();
    let (url, server) = serve_loopback(1, vec![Reply::Raw(reply)]);
    let mut mcp = Server::start();
    let (failed, text) = call_text(
        &mut mcp,
        "download-url-to-file",
        json!({ "items": [{ "url": url, "path": target }] }),
    );
    server.join().unwrap();
    assert!(failed, "{text}");
    assert!(text.contains("hard 200000000-byte ceiling"), "{text}");
    assert!(!text.contains("larger maxBytes"), "{text}");
}
#[test]
fn abandoned_temp_files_are_swept() {
    let dir = TempDir::new("orphans");
    let old = SystemTime::now() - Duration::from_secs(3_600);
    let mut held = Vec::new();
    for (name, aged) in [
        (".download-1-0.tmp", true),
        (".download-2-0.tmp", true),
        (".download-3-0.tmp", false),
        (".download-notes.tmp", true),
    ] {
        let file = fs::File::create(dir.path().join(name)).unwrap();
        if aged {
            file.set_modified(old).unwrap();
        }
        held.push(file);
    }
    // 두 번째 파일만 살아 있는 다운로드처럼 잠금 유지
    held[1].try_lock().unwrap();
    held.swap_remove(3);
    held.remove(2);
    held.remove(0);
    let (url, server) = serve_loopback(1, vec![page("text/plain", b"fresh")]);
    let mut mcp = Server::start();
    let target = dir.path().join("new.txt").display().to_string();
    let (failed, text) = call_text(
        &mut mcp,
        "download-url-to-file",
        json!({ "items": [{ "url": url, "path": target }] }),
    );
    server.join().unwrap();
    assert!(!failed, "{text}");
    assert_eq!(
        file_names(dir.path()),
        [
            ".download-2-0.tmp",
            ".download-3-0.tmp",
            ".download-notes.tmp",
            "new.txt"
        ]
    );
}
#[test]
fn proxy_variables_do_not_break_the_ureq_transport() {
    let dir = TempDir::new("proxy-env");
    let config = ureq_config(dir.path());
    let (url, server) = serve_loopback(1, vec![page("text/plain", b"direct")]);
    let proxy = "http://127.0.0.1:9";
    let mut mcp = Server::start_with_env(
        Some(&config),
        &[
            ("HTTP_PROXY", proxy),
            ("HTTPS_PROXY", proxy),
            ("ALL_PROXY", proxy),
            ("NO_PROXY", ""),
        ],
    );
    let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
    let requests = server.join().unwrap();
    assert!(!failed, "{text}");
    assert!(text.ends_with("direct"), "{text}");
    assert!(requests[0].starts_with("GET / "), "{}", requests[0]);
}
#[test]
fn raw_utf8_location_is_followed() {
    let dir = TempDir::new("utf8-location");
    let config = ureq_config(dir.path());
    for config in [None, Some(config.as_path())] {
        let (url, server) = serve_loopback(
            2,
            vec![
                Reply::Redirect {
                    location: "/한글?q=값".to_string(),
                },
                page("text/plain", b"arrived"),
            ],
        );
        let mut mcp = Server::start_with_config(config);
        let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
        let requests = server.join().unwrap();
        assert!(!failed, "{text}");
        assert!(text.ends_with("arrived"), "{text}");
        assert!(
            requests[1].starts_with("GET /%ED%95%9C%EA%B8%80?q=%EA%B0%92 "),
            "{}",
            requests[1]
        );
    }
}
#[test]
fn declared_and_detected_charsets_decode() {
    let wrap = |head: &str| [head.as_bytes(), HANGUL, b"</p>"].concat();
    let late_meta = format!(
        "<html><head><script>var s='<meta charset=utf-8>';</script>{}<meta charset=\"euc-kr\"></head><p>",
        "<!-- padding -->".repeat(300)
    );
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend("<p>한글</p>".encode_utf16().flat_map(u16::to_le_bytes));
    let cases = [
        ("text/html; charset=MS949", wrap("<p>")),
        ("text/html; charset=cp949", wrap("<p>")),
        (
            "application/xml",
            wrap("<?xml version='1.0' encoding='euc-kr'?><p>"),
        ),
        ("text/html", wrap(&late_meta)),
        ("text/html", utf16),
        ("text/html; charset=utf-8", wrap("<p>")),
        ("text/plain", "charset=euc-kr 한글".as_bytes().to_vec()),
    ];
    let mut mcp = Server::start();
    for (content_type, body) in cases {
        let (url, server) = serve_loopback(1, vec![page(content_type, &body)]);
        let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
        server.join().unwrap();
        assert!(!failed, "{content_type}: {text}");
        assert!(text.contains("한글"), "{content_type}: {text}");
        assert!(!text.contains('\u{FFFD}'), "{content_type}: {text}");
    }
}
#[test]
fn web_extract_reads_legacy_files_and_rejects_unreadable_ones() {
    let dir = TempDir::new("extract");
    let write = |name: &str, body: &[u8]| {
        let path = dir.path().join(name);
        fs::write(&path, body).unwrap();
        path.display().to_string()
    };
    let declared = [
        b"<meta http-equiv=content-type content='text/html; charset=euc-kr'><p>",
        HANGUL,
    ]
    .concat();
    let mut mcp = Server::start();
    for path in [
        write("declared.html", &declared),
        write("bare.html", &[b"<p>", HANGUL].concat()),
    ] {
        let (failed, text) = call_text(
            &mut mcp,
            "convert-html-to-text",
            json!({ "items": [{ "path": path }] }),
        );
        assert!(!failed, "{text}");
        assert!(text.ends_with("한글"), "{text}");
    }
    for (path, expected) in [
        (write("doc.pdf", b"%PDF-1.7\n1 0 obj"), "PDF document"),
        (write("app.html", b"<script>run()</script>"), "scripts"),
        (write("empty.html", b""), "body is empty"),
    ] {
        let (failed, text) = call_text(
            &mut mcp,
            "convert-html-to-text",
            json!({ "items": [{ "path": path }] }),
        );
        assert!(failed, "{expected}: {text}");
        assert!(text.contains(expected), "{expected}: {text}");
    }
}
#[test]
fn dns_lookup_stays_inside_the_time_limit() {
    let dir = TempDir::new("dns");
    let config = ureq_config(dir.path());
    for config in [None, Some(config.as_path())] {
        // 점 없는 이름은 로컬 이름 조회(LLMNR)가 1초 넘게 응답을 기다림
        let name = config.map_or("wreq", |_| "ureq");
        let url = format!("http://no-host-{name}-{}/", std::process::id());
        let mut mcp = Server::start_with_config(config);
        let watch = Stopwatch::start();
        let (failed, text) = call_text(
            &mut mcp,
            "fetch-page-text",
            json!({ "url": url, "timeoutMs": 200, "fallback": false }),
        );
        let lap = watch.stop();
        assert!(failed, "{text}");
        lap.check(lap.took, Duration::from_millis(1_000), CEILING);
    }
}
#[test]
fn unreadable_pages_are_errors_with_a_next_step() {
    let cases = [
        (
            page("application/pdf", b"%PDF-1.7\n1 0 obj"),
            "markdown",
            "download-url-to-file",
        ),
        (
            page("application/octet-stream", b"\x00\x01\x02data"),
            "html",
            "binary data",
        ),
        (
            page(
                "text/html",
                b"<title>App</title><div id=root></div><script>run()</script>",
            ),
            "readability",
            "scripts",
        ),
        (
            page(
                "text/html",
                b"<meta http-equiv=\"refresh\" content=\"0; url=/next?a=1&amp;b=2\">",
            ),
            "markdown",
            "/next?a=1&b=2",
        ),
        (page("text/html", b""), "html", "body is empty"),
        (raw("302 Found", "", b""), "markdown", "HTTP 302"),
    ];
    let mut mcp = Server::start();
    for (reply, dump, expected) in cases {
        let (url, server) = serve_loopback(1, vec![reply]);
        let (failed, text) = call_text(
            &mut mcp,
            "fetch-page-text",
            json!({ "url": url, "dump": dump }),
        );
        server.join().unwrap();
        assert!(failed, "{expected}: {text}");
        assert!(text.contains(expected), "{expected}: {text}");
    }
    // 링크 없는 정상 문서는 links 결과가 비어도 성공
    let (url, server) = serve_loopback(1, vec![page("text/html", b"<p>plain</p>")]);
    let (failed, text) = call_text(
        &mut mcp,
        "fetch-page-text",
        json!({ "url": url, "dump": "links" }),
    );
    server.join().unwrap();
    assert!(!failed, "{text}");
}
#[test]
fn login_redirect_is_never_a_success() {
    let dir = TempDir::new("login");
    let target = dir.path().join("saved.html").display().to_string();
    let mut mcp = Server::start();
    for (tool, key) in [
        ("fetch-page-text", "url"),
        ("read-whole-files", "path"),
        ("download-url-to-file", "url"),
    ] {
        let login = page("text/html", b"<a href=#m>Skip to main content</a>");
        let location = "/login/?reason=closed".to_string();
        let (url, server) = serve_loopback(2, vec![Reply::Redirect { location }, login]);
        let mut item = json!({ key: format!("{url}topic") });
        match tool {
            "read-whole-files" => item["isUrl"] = json!(true),
            "download-url-to-file" => item["path"] = json!(target),
            _ => {}
        }
        let (failed, text) = call_text(&mut mcp, tool, json!({ "items": [item] }));
        server.join().unwrap();
        assert!(failed, "{tool}: {text}");
        assert!(text.contains("login page in place"), "{tool}: {text}");
        assert!(text.contains("/login/?reason=closed"), "{tool}: {text}");
    }
    assert!(file_names(dir.path()).is_empty());
}
// 큰 머리말은 봇 판정용 앞부분(256KB) 밖의 본문
#[test]
fn download_judges_a_login_address_by_its_page() {
    let dir = TempDir::new("login-file");
    let config = ureq_config(dir.path());
    let article = format!("<p>{}</p>", "How single sign-on works. ".repeat(40));
    let late_article = format!("<style>{}</style>{article}", "a{} ".repeat(80_000));
    let password = format!("{article}<form><input type=\"password\"></form>");
    for config in [None, Some(config.as_path())] {
        let mut mcp = Server::start_with_config(config);
        for (name, location, body, is_saved) in [
            ("article.html", "/docs/sso", &article, true),
            ("late.html", "/docs/sso", &late_article, true),
            ("form.html", "/sso", &password, false),
            ("return.html", "/sso?next=%2Fr%2F2", &article, false),
        ] {
            let target = dir.path().join(name);
            let location = location.to_string();
            let replies = vec![
                Reply::Redirect { location },
                page("text/html", body.as_bytes()),
            ];
            let (url, server) = serve_loopback(2, replies);
            let item = json!({ "url": format!("{url}r/2"), "path": target.display().to_string() });
            let (failed, text) =
                call_text(&mut mcp, "download-url-to-file", json!({ "items": [item] }));
            server.join().unwrap();
            assert_eq!(!failed, is_saved, "{name}: {text}");
            assert_eq!(target.exists(), is_saved, "{name}");
            if is_saved {
                assert_eq!(fs::read_to_string(&target).unwrap(), *body, "{name}");
                fs::remove_file(&target).unwrap();
                continue;
            }
            assert!(text.contains("login page in place"), "{name}: {text}");
        }
    }
}
#[test]
fn nearly_empty_shell_carries_a_note_and_short_pages_do_not() {
    let shell = format!(
        "<p>Skip to content</p><script>{}</script>",
        "x".repeat(30_000)
    );
    let mut mcp = Server::start();
    for (path, content_type, body, dump, has_note) in [
        ("", "text/html", shell.as_str(), "markdown", true),
        ("", "text/html", shell.as_str(), "text", true),
        ("", "text/html", shell.as_str(), "html", false),
        ("", "text/html", "<p>pong</p>", "markdown", false),
        ("login", "text/html", "<p>Sign in</p>", "markdown", false),
        ("", "application/json", "{\"ok\":true}", "markdown", false),
        ("", "text/plain", "1", "text", false),
    ] {
        for fallback in [true, false] {
            let (url, server) = serve_loopback(1, vec![page(content_type, body.as_bytes())]);
            let arguments =
                json!({ "url": format!("{url}{path}"), "dump": dump, "fallback": fallback });
            let (failed, text) = call_text(&mut mcp, "fetch-page-text", arguments);
            server.join().unwrap();
            assert!(!failed, "{body:.40}: {text:.300}");
            assert_eq!(
                text.contains("[note: nearly no text"),
                has_note,
                "{body:.40} as {dump}: {text:.300}"
            );
        }
    }
}
#[test]
fn gzip_bodies_are_decoded() {
    let dir = TempDir::new("gzip");
    let config = ureq_config(dir.path());
    let headers = "Content-Type: text/plain\r\nContent-Encoding: gzip\r\n";
    for config in [None, Some(config.as_path())] {
        let (url, server) = serve_loopback(1, vec![raw("200 OK", headers, GZIP_BODY)]);
        let mut mcp = Server::start_with_config(config);
        let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
        let requests = server.join().unwrap();
        assert!(!failed, "{text}");
        assert!(text.ends_with("gzip loopback ok"), "{text}");
        let accepted = requests[0].to_ascii_lowercase();
        assert!(header_value(&accepted, "accept-encoding").contains("gzip"));
    }
}
#[test]
fn undecodable_content_encoding_is_an_error() {
    let dir = TempDir::new("brotli");
    let config = ureq_config(dir.path());
    let headers = "Content-Type: text/plain\r\nContent-Encoding: br\r\n";
    let (url, server) = serve_loopback(1, vec![raw("200 OK", headers, b"\x0b\x02\x80abc")]);
    let mut mcp = Server::start_with_config(Some(&config));
    let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
    server.join().unwrap();
    assert!(failed, "{text}");
    assert!(text.contains("Content-Encoding br"), "{text}");
}
#[test]
fn later_offset_pages_reuse_the_rendered_page() {
    let (url, server) = serve_loopback(
        3,
        vec![
            page("text/plain", b"0123456789"),
            page("text/plain", b"changed!!!"),
        ],
    );
    let mut mcp = Server::start();
    let mut pages = Vec::new();
    for offset in [0, 4, 8, 0] {
        let (failed, text) = call_text(
            &mut mcp,
            "fetch-page-text",
            json!({ "url": url, "offset": offset, "maxChars": 4 }),
        );
        assert!(!failed, "{text}");
        pages.push(text);
    }
    let requests = server.join().unwrap();
    assert!(
        pages[1].contains("4567\n[more: next offset=8 of 10"),
        "{}",
        pages[1]
    );
    assert!(pages[2].ends_with("\n89"), "{}", pages[2]);
    // offset 0 은 항상 새로 받음
    assert!(pages[3].contains("chan"), "{}", pages[3]);
    assert_eq!(requests.len(), 2);
}
#[cfg(feature = "web-wreq")]
#[test]
fn self_redirect_that_sets_a_cookie_is_followed() {
    let bounce = raw(
        "302 Found",
        "Location: /\r\nSet-Cookie: gate=open; Path=/\r\n",
        b"",
    );
    let (url, server) = serve_loopback(2, vec![bounce, page("text/plain", b"let in")]);
    let mut mcp = Server::start();
    let (failed, text) = call_text(&mut mcp, "fetch-page-text", json!({ "url": url }));
    let requests = server.join().unwrap();
    assert!(!failed, "{text}");
    assert!(text.ends_with("let in"), "{text}");
    assert_eq!(requests.len(), 2);
    let second = requests[1].to_ascii_lowercase();
    assert_eq!(header_value(&second, "cookie"), "gate=open");
}
#[cfg(feature = "web-wreq")]
#[test]
fn self_redirect_loop_with_cookies_stays_bounded() {
    let bounce = raw(
        "302 Found",
        "Location: /\r\nSet-Cookie: gate=shut; Path=/\r\n",
        b"",
    );
    let (url, server) = serve_loopback(10, vec![bounce]);
    let mut mcp = Server::start();
    let (failed, text) = call_text(
        &mut mcp,
        "fetch-page-text",
        json!({ "url": url, "maxRedirects": 3 }),
    );
    let requests = server.join().unwrap();
    assert!(failed, "{text}");
    assert!(text.contains("Too many HTTP redirects (> 3)"), "{text}");
    assert_eq!(requests.len(), 4);
}
// 공인 IP 요청을 로컬 프록시가 대신 답하므로 인터넷을 쓰지 않는다.
#[cfg(feature = "web-wreq")]
#[test]
fn public_page_cannot_redirect_to_loopback() {
    let secret = TcpListener::bind("127.0.0.1:0").unwrap();
    secret.set_nonblocking(true).unwrap();
    let location = format!("http://{}/admin", secret.local_addr().unwrap());
    let (proxy, server) = serve_loopback(1, vec![Reply::Redirect { location }]);
    let dir = TempDir::new("public-redirect");
    let config = dir.path().join("proxy.toml");
    fs::write(&config, format!("[web]\nproxy = \"{proxy}\"\n")).unwrap();
    let mut mcp = Server::start_with_config(Some(&config));
    let (failed, text) = call_text(
        &mut mcp,
        "fetch-page-text",
        json!({ "url": "http://8.8.8.8/", "timeoutMs": 3000 }),
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1, "{text}");
    assert!(failed, "{text}");
    assert!(text.contains("Blocked non-public address"), "{text}");
    assert_no_pending_connection(&secret);
}
