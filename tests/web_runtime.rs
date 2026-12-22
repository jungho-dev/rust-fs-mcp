//! web_runtime.rs
//!
//! End-to-end stdio server checks for the web tools: loopback web-fetch, download-to-file,
//! file-read isUrl, default Chrome149 profile headers, bare-403 identity retry, SSRF rejection,
//! invalid search engine, and the [web] transport="ureq" config fallback. The live Bing smoke
//! test is ignored unless explicitly requested with --ignored.
//!

use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// 1. Expected header values ---------------------------------------------------
#[cfg(feature = "web-wreq")]
const CHROME149_UA: &str = "mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/149.0.0.0 safari/537.36";
#[cfg(feature = "web-wreq")]
const CHROME148_UA: &str = "mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/148.0.0.0 safari/537.36";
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
        let binary = server_bin();
        let mut command = Command::new(&binary);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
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
            Duration::from_secs(10),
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
    }
}
fn read_request(stream: &mut TcpStream) -> String {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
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
                    if started.elapsed() > Duration::from_secs(12) {
                        break;
                    }
                    if !requests.is_empty() {
                        let idle = *idle_since.get_or_insert_with(Instant::now);
                        if idle.elapsed() > Duration::from_millis(1_500) {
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
        "web-fetch",
        json!({ "url": url, "dump": "text" }),
        Duration::from_secs(10),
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
        "download-to-file",
        json!({ "items": [{ "url": url, "path": destination.display().to_string() }] }),
        Duration::from_secs(10),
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
        "file-read",
        json!({ "items": [{ "path": url, "isUrl": true }] }),
        Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": url, "dump": "text" }),
        Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": url, "dump": "text", "fallback": false }),
        Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": "http://169.254.169.254/latest/meta-data/", "fallback": false }),
        Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": redirect_url, "fallback": false }),
        Duration::from_secs(10),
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
        "file-read",
        json!({ "items": [{ "path": "http://192.168.1.1/private", "isUrl": true }] }),
        Duration::from_secs(10),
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
        "download-to-file",
        json!({ "items": [{ "url": "http://10.0.0.1/file", "path": destination.display().to_string() }] }),
        Duration::from_secs(10),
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
            "web-fetch",
            json!({ "url": url, "fallback": false }),
            Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": url, "fallback": false }),
        Duration::from_secs(10),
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
        "web-fetch",
        json!({ "url": localhost_url, "dump": "text" }),
        Duration::from_secs(10),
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
        "web-search",
        json!({ "query": "rust programming language", "engine": "yandex" }),
        Duration::from_secs(10),
    );
    assert!(is_error(&invalid), "{invalid}");
    let text = result_text(&invalid);
    assert!(text.contains("Unknown engine 'yandex'"), "{text}");
    assert!(
        text.contains("(use auto|bing|ddg|duckduckgo|google)"),
        "{text}"
    );

    let paged_auto = mcp.call(
        "web-search",
        json!({ "query": "rust", "engine": "auto", "page": 2 }),
        Duration::from_secs(10),
    );
    assert!(is_error(&paged_auto), "{paged_auto}");
    let paged_text = result_text(&paged_auto);
    assert!(
        paged_text.contains("page 2 is supported only with engine bing"),
        "{paged_text}"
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
        "web-fetch",
        json!({ "url": url, "dump": "text" }),
        Duration::from_secs(10),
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

// 9. Live Bing smoke ----------------------------------------------------------
#[test]
#[ignore = "live network: Bing smoke through the real stdio server"]
fn live_bing_smoke_returns_results() {
    let mut mcp = Server::start();
    let page1 = mcp.call(
        "web-search",
        json!({ "query": "rust programming language" }),
        Duration::from_secs(40),
    );
    println!("LIVE_BING_AUTO_PAGE1={page1}");
    assert!(!is_error(&page1), "{page1}");
    let page1_text = result_text(&page1);
    assert!(page1_text.contains("results for"), "{page1_text}");
    assert!(page1_text.contains("\n1. "), "{page1_text}");
    assert!(page1_text.contains("http"), "{page1_text}");

    let bing1 = mcp.call(
        "web-search",
        json!({ "query": "rust programming language", "engine": "bing" }),
        Duration::from_secs(40),
    );
    println!("LIVE_BING_ENGINE_PAGE1={bing1}");
    assert!(!is_error(&bing1), "{bing1}");
    let bing1_text = result_text(&bing1);
    assert!(bing1_text.contains("Bing results for"), "{bing1_text}");
    assert!(bing1_text.contains("\n1. "), "{bing1_text}");

    let page2 = mcp.call(
        "web-search",
        json!({ "query": "rust programming language", "engine": "bing", "page": 2 }),
        Duration::from_secs(40),
    );
    println!("LIVE_BING_PAGE2={page2}");
    assert!(!is_error(&page2), "{page2}");
    let page2_text = result_text(&page2);
    println!(
        "LIVE_BING_PAGE2_TEXT={}",
        page2_text.chars().take(800).collect::<String>()
    );
    assert!(page2_text.contains("Bing results for"), "{page2_text}");
}
