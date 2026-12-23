//! loopback.rs
//! core::call::budget::loopback
//!
//! Test-only accept for the fake servers of the test suite.
//! A server whose client never connects, or goes silent without closing, ends by itself, so a test that joins its thread fails instead of hanging.
//! The integration tests include this file by path.
//!

use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

// 연결과 읽기 각각의 대기 한도
const CLIENT_LIMIT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(5);

// 한도 안에 연결이 없거나 수신이 실패하면 None
pub fn accept_client(listener: &TcpListener) -> Option<TcpStream> {
    let give_up_at = Instant::now() + CLIENT_LIMIT;
    listener.set_nonblocking(true).ok()?;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                // Windows 는 논블로킹 상태까지 물려받음
                stream.set_nonblocking(false).ok()?;
                stream.set_read_timeout(Some(CLIENT_LIMIT)).ok()?;
                return Some(stream);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < give_up_at => {
                thread::sleep(POLL);
            }
            Err(_) => return None,
        }
    }
}
