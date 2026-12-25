//! gate.rs
//! core::web::gate
//!
//! Loopback filtering proxy that a started browser is bound to. Every connection of the page goes
//! through the same SSRF check as http_fetch and is dialed to the checked address, so scripts of a
//! public page reach neither private hosts nor this computer. A closed gate refuses everything.
//! A host known to drop connections is refused at once (dial), so it does not hold up the page,
//! unless the gate was opened in a redial scope.
//!

use super::dial::{DIALER, DialTerms, enter_redial_scope, is_redial_scope};
use super::http::{FetchOptions, UrlParts, resolve_and_check};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_HEAD_BYTES: usize = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const REFUSED: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

// 1. Reach --------------------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Reach {
    Closed,
    Open { private: bool, loopback: bool },
}
impl Reach {
    // 원 대상이 속한 망까지만 개방
    pub(super) fn of_page(url: &str, allow_private: bool) -> Result<Self, String> {
        let private = resolve_and_check(url, false).is_err();
        let (_, addrs) = resolve_target(url, allow_private && private)?;
        Ok(Self::Open {
            private: allow_private && private,
            loopback: addrs.iter().any(is_loopback),
        })
    }
}

// 2. Gate ---------------------------------------------------------------------
pub(super) struct Gate {
    port: u16,
    stopping: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}
impl Gate {
    pub(super) fn open(reach: Reach) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|error| format!("filter proxy could not listen: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("filter proxy has no address: {error}"))?
            .port();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let is_redial = is_redial_scope();
        let acceptor = thread::Builder::new()
            .name("web-gate".to_string())
            .spawn(move || accept_clients(&listener, reach, is_redial, &stop_flag))
            .map_err(|error| format!("filter proxy could not start: {error}"))?;
        Ok(Self {
            port,
            stopping,
            acceptor: Some(acceptor),
        })
    }
    pub(super) fn port(&self) -> u16 {
        self.port
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);

        // accept 대기 해제
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let woken = TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok();
        let acceptor = self.acceptor.take().filter(|_| woken);
        if acceptor.is_some_and(|handle| handle.join().is_err()) {
            eprintln!("[rust-fs-mcp] web filter proxy ended with a panic");
        }
    }
}

// 3. Connections --------------------------------------------------------------
fn accept_clients(listener: &TcpListener, reach: Reach, is_redial: bool, stopping: &AtomicBool) {
    for client in listener.incoming() {
        if stopping.load(Ordering::Relaxed) {
            return;
        }
        let Ok(client) = client else {
            continue;
        };
        let served = thread::Builder::new()
            .name("web-gate-link".to_string())
            .spawn(move || {
                let _redial = enter_redial_scope(is_redial);
                serve_client(client, reach);
            });
        if let Err(error) = served {
            eprintln!("[rust-fs-mcp] web filter proxy dropped a connection: {error}");
        }
    }
}
fn serve_client(mut client: TcpStream, reach: Reach) {
    let Ok((head, rest)) = read_head(&mut client) else {
        return;
    };
    let Ok((mut server, opening)) = open_route(&head, reach) else {
        // 거절 응답 미수신은 연결 종료로 충분
        let _ = client.write_all(REFUSED);
        return;
    };
    let greeted = match opening {
        Some(request) => server.write_all(request.as_bytes()),
        None => client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n"),
    };
    if greeted.and_then(|()| server.write_all(&rest)).is_ok() {
        relay_both_ways(client, server);
    }
}
fn read_head(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = received.windows(4).position(|part| part == b"\r\n\r\n") {
            let rest = received.split_off(end + 4);
            client.set_read_timeout(None)?;
            return Ok((String::from_utf8_lossy(&received).into_owned(), rest));
        }
        let read = client.read(&mut chunk)?;
        if read == 0 || received.len() + read > MAX_HEAD_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        received.extend_from_slice(&chunk[..read]);
    }
}

// CONNECT는 터널, 평문 요청은 origin-form 재작성 문자열을 함께 반환
fn open_route(head: &str, reach: Reach) -> Result<(TcpStream, Option<String>), String> {
    let Reach::Open { private, loopback } = reach else {
        return Err("gate is closed".to_string());
    };
    let (request_line, headers) = head.split_once("\r\n").unwrap_or((head, ""));
    let mut words = request_line.split(' ');
    let method = words.next().unwrap_or_default();
    let target = words.next().unwrap_or_default();
    let tunnel = method.eq_ignore_ascii_case("CONNECT");
    let url = if tunnel {
        format!("https://{target}/")
    } else {
        target.to_string()
    };

    // 1) 대상 주소 검사
    let (parts, addrs) = resolve_target(&url, private)?;
    if !loopback && addrs.iter().any(is_loopback) {
        return Err("loopback target from a public page".to_string());
    }

    // 2) 검사한 주소로만 연결
    let terms = DialTerms::from(&FetchOptions::default());
    let server = DIALER
        .connect_host(&parts.host, parts.port, &addrs, terms)
        .map_err(|reason| format!("no address of {target} answered: {reason}"))?;
    if tunnel {
        return Ok((server, None));
    }
    let path = url
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|start| &rest[start..]))
        .unwrap_or("/");
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    for header in headers.split("\r\n").filter(|line| !line.is_empty()) {
        let name = header.split(':').next().unwrap_or_default();
        let hop_header = name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("proxy-authorization");
        if !hop_header {
            request.push_str(header);
            request.push_str("\r\n");
        }
    }
    request.push_str("Connection: close\r\n\r\n");
    Ok((server, Some(request)))
}
fn resolve_target(url: &str, private: bool) -> Result<(UrlParts, Vec<SocketAddr>), String> {
    let (parts, addrs) = resolve_and_check(url, private)?;
    if !addrs.is_empty() {
        return Ok((parts, addrs));
    }
    let addrs = (parts.host.as_str(), parts.port)
        .to_socket_addrs()
        .map_err(|error| format!("Failed to resolve host {}: {error}", parts.host))?
        .collect();
    Ok((parts, addrs))
}
fn is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().to_canonical().is_loopback()
}
fn relay_both_ways(client: TcpStream, server: TcpStream) {
    let (Ok(client_reader), Ok(server_writer)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    let upload = thread::Builder::new()
        .name("web-gate-up".to_string())
        .spawn(move || relay(client_reader, server_writer));
    if upload.is_ok() {
        relay(server, client);
    }
}
// 한쪽이 끝나면 양쪽을 닫아 반대 방향 스레드까지 종료
fn relay(mut source: TcpStream, mut sink: TcpStream) {
    let _ = io::copy(&mut source, &mut sink);
    let _ = source.shutdown(Shutdown::Both);
    let _ = sink.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::dial::{enter_redial_scope, remember_drop};
    use crate::core::web::http::serve_loopback_http;

    fn ask(gate: &Gate, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, gate.port())).unwrap();
        stream.set_read_timeout(Some(HEAD_TIMEOUT)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        let mut chunk = [0u8; 1024];
        while !answer.contains("\r\n\r\n") || answer.contains("Content-Length: 5") {
            let read = stream.read(&mut chunk).unwrap_or(0);
            answer.push_str(&String::from_utf8_lossy(&chunk[..read]));
            if read == 0 || answer.ends_with("hello") {
                break;
            }
        }
        answer
    }

    #[test]
    fn closed_gate_refuses_every_target() {
        let gate = Gate::open(Reach::Closed).unwrap();
        for request in [
            "CONNECT 8.8.8.8:443 HTTP/1.1\r\n\r\n",
            "GET http://127.0.0.1:1/ HTTP/1.1\r\n\r\n",
        ] {
            assert!(ask(&gate, request).starts_with("HTTP/1.1 403"), "{request}");
        }
    }
    #[test]
    fn public_page_reaches_neither_loopback_nor_private_hosts() {
        let gate = Gate::open(Reach::Open {
            private: false,
            loopback: false,
        })
        .unwrap();
        for request in [
            "GET http://127.0.0.1:47330/ HTTP/1.1\r\n\r\n",
            "CONNECT localhost:9222 HTTP/1.1\r\n\r\n",
            "CONNECT [::1]:9222 HTTP/1.1\r\n\r\n",
            "CONNECT [::ffff:127.0.0.1]:9222 HTTP/1.1\r\n\r\n",
            "CONNECT 192.168.0.1:80 HTTP/1.1\r\n\r\n",
            "GET http://169.254.169.254/latest HTTP/1.1\r\n\r\n",
            "GET file:///c:/x HTTP/1.1\r\n\r\n",
            "broken\r\n\r\n",
        ] {
            assert!(ask(&gate, request).starts_with("HTTP/1.1 403"), "{request}");
        }
    }
    #[test]
    fn plain_request_is_forwarded_in_origin_form() {
        let (url, server) = serve_loopback_http(0, |request| {
            assert!(
                request.starts_with("GET /page?q=1 HTTP/1.1\r\n"),
                "{request}"
            );
            assert!(!request.contains("Proxy-Connection"), "{request}");
            assert!(request.contains("Connection: close"), "{request}");
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_string()
        });
        let gate = Gate::open(Reach::of_page(&url, false).unwrap()).unwrap();
        let answer = ask(
            &gate,
            &format!(
                "GET {url}page?q=1 HTTP/1.1\r\nHost: x\r\nProxy-Connection: keep-alive\r\n\r\n"
            ),
        );
        assert!(answer.ends_with("hello"), "{answer}");
        assert_eq!(server.join().unwrap(), 1);
    }
    #[test]
    fn gate_threads_keep_the_redial_scope() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        remember_drop(addr);
        for (is_redial, status) in [(false, 403), (true, 200)] {
            let _redial = enter_redial_scope(is_redial);
            let gate = Gate::open(Reach::Open {
                private: false,
                loopback: true,
            })
            .unwrap();
            let answer = ask(&gate, &format!("CONNECT {addr} HTTP/1.1\r\n\r\n"));
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{answer}"
            );
        }
    }
    #[test]
    fn reach_follows_the_page_network() {
        assert_eq!(
            Reach::of_page("http://127.0.0.1:1/", true).unwrap(),
            Reach::Open {
                private: false,
                loopback: true
            }
        );
        assert_eq!(
            Reach::of_page("https://8.8.8.8/", true).unwrap(),
            Reach::Open {
                private: false,
                loopback: false
            }
        );
        assert_eq!(
            Reach::of_page("http://192.168.0.1/", true).unwrap(),
            Reach::Open {
                private: true,
                loopback: false
            }
        );
        assert!(Reach::of_page("http://192.168.0.1/", false).is_err());
    }
}
