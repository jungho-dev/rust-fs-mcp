//! fake_server.rs
//! core::sql::fake_server
//!
//! Test-only loopback MySQL server that replays prepared replies and records the client requests.
//! A second, live server answers every statement with OK and hangs or trickles on marked ones.
//! Holds the packet builders and sample values the unit tests of this folder share.
//!

use super::connection::COM_QUIT;
use super::handshake::{CLIENT_CONNECT_WITH_DB, CLIENT_LENENC_AUTH_DATA};
use super::handshake::{NATIVE_PLUGIN, REQUIRED_SERVER_FLAGS};
use super::packet::FRAGMENT_BYTES;
use super::types::{ConnectOptions, RowLimits, column_type};
use crate::core::call::budget::CallBudget;
use crate::core::call::budget::loopback::accept_client;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(super) const TEST_NONCE: &[u8; 20] = b"abcdefghijklmnopqrst";
pub(super) const SWITCH_NONCE: &[u8; 20] = b"ABCDEFGHIJKLMNOPQRST";
pub(super) const TEST_PASSWORD: &str = "secret-pw";
// node:crypto 생성 1024비트 테스트 키
pub(super) const TEST_PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\n\
    MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDnI+VuXgMZEbYClOpqIbN9FfcA\n\
    As82siH1PFE9pJGjpU6ONsb0cUlqwint4PqSsGMplY2fQFYlLOMNHucB2l2LbbKl\n\
    7bQmP0MK9sNQ3fbOnkkljxcbhH8i0/7yr4fTmyKdAYej+eyYHZospnCk/gJ9nkOd\n\
    OJhJFY6II3NwZOlfOwIDAQAB\n\
    -----END PUBLIC KEY-----\n";
pub(super) const OK_PAYLOAD: [u8; 7] = [0x00, 0, 0, 2, 0, 0, 0];
pub(super) const UNLIMITED: RowLimits = RowLimits {
    max_rows: usize::MAX,
    max_bytes: usize::MAX,
};

// 1. Shared test fixtures -----------------------------------------------------
// 연속 순번 프레임 (0xFFFFFF 분할 포함)
pub(super) fn frame_packets(first_sequence: u8, payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut sequence = first_sequence;
    for payload in payloads {
        let mut rest = payload.as_slice();
        loop {
            let (fragment, tail) = rest.split_at(rest.len().min(FRAGMENT_BYTES));
            frames.extend_from_slice(&(fragment.len() as u32).to_le_bytes()[..3]);
            frames.push(sequence);
            frames.extend_from_slice(fragment);
            sequence = sequence.wrapping_add(1);
            rest = tail;
            if fragment.len() < FRAGMENT_BYTES {
                break;
            }
        }
    }
    frames
}
pub(super) fn build_greeting(plugin: &str) -> Vec<u8> {
    let capabilities = REQUIRED_SERVER_FLAGS | CLIENT_CONNECT_WITH_DB | CLIENT_LENENC_AUTH_DATA;
    let mut greeting = vec![10];
    greeting.extend_from_slice(b"8.0.0-fake\0");
    greeting.extend_from_slice(&77u32.to_le_bytes());
    greeting.extend_from_slice(&TEST_NONCE[..8]);
    greeting.push(0);
    greeting.extend_from_slice(&capabilities.to_le_bytes()[..2]);
    greeting.extend_from_slice(&[255, 2, 0]);
    greeting.extend_from_slice(&capabilities.to_le_bytes()[2..]);
    greeting.push(21);
    greeting.extend_from_slice(&[0; 10]);
    greeting.extend_from_slice(&TEST_NONCE[8..]);
    greeting.push(0);
    greeting.extend_from_slice(plugin.as_bytes());
    greeting.push(0);
    greeting
}
// 텍스트 결과 집합 패킷 본문 목록
pub(super) fn build_result_payloads(
    names: &[&str],
    rows: &[Vec<Option<&[u8]>>],
    last_status: u16,
) -> Vec<Vec<u8>> {
    let mut payloads = vec![vec![names.len() as u8]];
    for name in names {
        let mut definition = Vec::new();
        for field in ["def", "db", "t", "t", name, name] {
            definition.push(field.len() as u8);
            definition.extend_from_slice(field.as_bytes());
        }
        definition.extend_from_slice(&[0x0C, 45, 0, 0, 1, 0, 0]);
        definition.extend_from_slice(&[column_type::VAR_STRING, 0x80, 0x00, 31, 0, 0]);
        payloads.push(definition);
    }
    payloads.push(vec![0xFE, 0, 0, 2, 0]);
    for row in rows {
        let mut cells = Vec::new();
        for cell in row {
            match cell {
                None => cells.push(0xFB),
                Some(bytes) if bytes.len() < 251 => {
                    cells.push(bytes.len() as u8);
                    cells.extend_from_slice(bytes);
                }
                Some(bytes) => {
                    cells.push(0xFE);
                    cells.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                    cells.extend_from_slice(bytes);
                }
            }
        }
        payloads.push(cells);
    }
    let mut last_payload = vec![0xFE, 0, 0];
    last_payload.extend_from_slice(&last_status.to_le_bytes());
    payloads.push(last_payload);
    payloads
}
// 준비 응답 루프백 서버
pub(super) fn spawn_fake_server(
    greeting: Vec<u8>,
    replies: Vec<Vec<u8>>,
) -> (ConnectOptions, JoinHandle<Vec<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let options = ConnectOptions {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
        user: "tester".into(),
        password: TEST_PASSWORD.into(),
        database: Some("db".into()),
        connect_timeout: Duration::from_secs(5),
        budget: CallBudget::start(Duration::from_secs(10)),
    };
    let server = thread::spawn(move || {
        let mut stream = accept_client(&listener).expect("no client connected");
        let mut requests = Vec::new();
        stream.write_all(&frame_packets(0, &[greeting])).unwrap();
        for reply in replies {
            let mut header = [0u8; 4];
            if stream.read_exact(&mut header).is_err() {
                break;
            }
            let request_len = u32::from_le_bytes([header[0], header[1], header[2], 0]);
            let mut request = vec![0u8; request_len as usize];
            if stream.read_exact(&mut request).is_err() || stream.write_all(&reply).is_err() {
                break;
            }
            requests.push(request);
        }
        // 남은 요청 패킷 (COM_QUIT, EOF, 오류 중 먼저 오는 것까지; FIN 유실 환경에서도 종료)
        let mut trailing = Vec::new();
        let mut header = [0u8; 4];
        while stream.read_exact(&mut header).is_ok() {
            let request_len = u32::from_le_bytes([header[0], header[1], header[2], 0]);
            let mut request = vec![0u8; request_len as usize];
            if stream.read_exact(&mut request).is_err() {
                break;
            }
            trailing.extend_from_slice(&header);
            trailing.extend_from_slice(&request);
            if request == [COM_QUIT] {
                break;
            }
        }
        requests.push(trailing);
        requests
    });
    (options, server)
}

// 2. Live server --------------------------------------------------------------
pub(crate) struct FakeMysql {
    pub(crate) port: u16,
    statements: Arc<Mutex<Vec<String>>>,
}
impl FakeMysql {
    // 연결 구분 없는 수신 순서
    pub(crate) fn statements(&self) -> Vec<String> {
        self.statements
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
// 연결마다 OK 응답, HANG 문장 무응답, TRICKLE 문장 100 ms 당 1바이트 (30초 분량)
pub(crate) fn spawn_live_mysql() -> FakeMysql {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let statements = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&statements);
    let serve_client = |mut stream: TcpStream, number: u32, recorded: &Mutex<Vec<String>>| {
        // 1. 인사말 (연결 번호 = 순번) 과 인증
        let mut greeting = build_greeting(NATIVE_PLUGIN);
        greeting[12..16].copy_from_slice(&number.to_le_bytes());
        stream.write_all(&frame_packets(0, &[greeting])).ok()?;
        let read_request = |stream: &mut TcpStream| -> Option<Vec<u8>> {
            let mut header = [0u8; 4];
            stream.read_exact(&mut header).ok()?;
            let request_len = u32::from_le_bytes([header[0], header[1], header[2], 0]);
            let mut request = vec![0u8; request_len as usize];
            stream.read_exact(&mut request).ok()?;
            Some(request)
        };
        read_request(&mut stream)?;
        let accepted = frame_packets(2, &[OK_PAYLOAD.to_vec()]);
        stream.write_all(&accepted).ok()?;

        // 2. 문장 기록과 응답
        let reply = frame_packets(1, &[OK_PAYLOAD.to_vec()]);
        loop {
            let request = read_request(&mut stream)?;
            if request == [COM_QUIT] {
                return Some(());
            }
            let sql = String::from_utf8_lossy(&request[1..]).into_owned();
            recorded
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(sql.clone());
            if sql.contains("HANG") {
                // 클라이언트가 닫을 때까지 무응답
                read_request(&mut stream);
                return None;
            }
            if sql.contains("TRICKLE") {
                let slow_reply = frame_packets(1, &[[&OK_PAYLOAD[..], &[0; 293]].concat()]);
                for byte in slow_reply {
                    stream.write_all(&[byte]).ok()?;
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            stream.write_all(&reply).ok()?;
        }
    };
    thread::spawn(move || {
        let clients = std::iter::from_fn(|| accept_client(&listener));
        for (number, stream) in (1u32..).zip(clients) {
            let recorded = Arc::clone(&recorded);
            thread::spawn(move || serve_client(stream, number, &recorded));
        }
    });
    FakeMysql { port, statements }
}
