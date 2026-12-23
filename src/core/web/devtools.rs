//! devtools.rs
//! core::web::devtools
//!
//! Minimal Chrome DevTools Protocol client over one loopback WebSocket: handshake, masked text
//! frames, request/response pairing, and the paused-request event queue. Every wait polls the
//! caller's Budget, so a hung browser never outlives the time limit or a cancel.
//!

use super::fallback::Budget;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(50);
const PAUSED_EVENT: &str = "Fetch.requestPaused";
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

#[derive(Debug, Eq, PartialEq)]
struct Frame {
    last: bool,
    opcode: u8,
    payload: Vec<u8>,
}

pub(super) struct DevTools {
    stream: TcpStream,
    inbox: Vec<u8>,
    message: Vec<u8>,
    paused: VecDeque<Value>,
    next_id: u64,
    session_id: String,
    budget: Budget,
    max_message: usize,
}
impl DevTools {
    pub(super) fn connect(
        port: u16,
        path: &str,
        budget: &Budget,
        max_message: usize,
    ) -> Result<Self, String> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
            .and_then(|stream| {
                stream.set_nodelay(true)?;
                stream.set_read_timeout(Some(POLL))?;
                stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                Ok(stream)
            })
            .map_err(|error| format!("browser debugging port did not answer: {error}"))?;
        let mut client = Self {
            stream,
            inbox: Vec::new(),
            message: Vec::new(),
            paused: VecDeque::new(),
            next_id: 0,
            session_id: String::new(),
            budget: budget.clone(),
            max_message,
        };
        client.shake_hands(port, path)?;
        client.attach_page()?;
        Ok(client)
    }
    // 응답을 기다리지 않는 명령 (가로챈 문서 요청이 끝나야 응답하는 이동용)
    pub(super) fn send(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let mut request = json!({ "id": self.next_id, "method": method, "params": params });
        if !self.session_id.is_empty() {
            request["sessionId"] = json!(self.session_id);
        }
        self.write_frame(OPCODE_TEXT, request.to_string().as_bytes())?;
        Ok(self.next_id)
    }
    pub(super) fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send(method, params)?;
        loop {
            let mut message = self.read_message()?;
            if message["id"].as_u64() != Some(id) {
                self.keep_paused(message);
                continue;
            }
            if let Some(detail) = message["error"]["message"].as_str() {
                return Err(format!("browser refused {method}: {detail}"));
            }
            return Ok(message["result"].take());
        }
    }
    pub(super) fn evaluate(&mut self, script: &str) -> Result<Value, String> {
        let params = json!({ "expression": script, "returnByValue": true });
        self.call("Runtime.evaluate", params)
            .map(|mut answer| answer["result"]["value"].take())
    }
    pub(super) fn next_paused_request(&mut self) -> Result<Value, String> {
        loop {
            if let Some(params) = self.paused.pop_front() {
                return Ok(params);
            }
            let message = self.read_message()?;
            self.keep_paused(message);
        }
    }
    fn keep_paused(&mut self, mut message: Value) {
        if message["method"] == PAUSED_EVENT {
            self.paused.push_back(message["params"].take());
        }
    }
    fn shake_hands(&mut self, port: u16, path: &str) -> Result<(), String> {
        // 1) 승격 요청 (루프백 상대라 고정 키)
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: cnVzdC1mcy1tY3AtY2RwIQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        self.stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("browser connection failed: {error}"))?;

        // 2) 승격 응답
        let end = loop {
            if let Some(end) = self.inbox.windows(4).position(|part| part == b"\r\n\r\n") {
                break end + 4;
            }
            self.read_more()?;
        };
        let head: Vec<u8> = self.inbox.drain(..end).collect();
        if head.starts_with(b"HTTP/1.1 101") {
            return Ok(());
        }
        Err("browser refused the debugging connection".to_string())
    }
    fn attach_page(&mut self) -> Result<(), String> {
        let target_id = loop {
            let listed = self.call("Target.getTargets", json!({}))?;
            let page = listed["targetInfos"]
                .as_array()
                .and_then(|targets| targets.iter().find(|target| target["type"] == "page"))
                .map(|target| target["targetId"].clone());
            if let Some(target_id) = page {
                break target_id;
            }
            thread::sleep(POLL);
        };
        let attached = self.call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )?;
        self.session_id = attached["sessionId"]
            .as_str()
            .ok_or_else(|| "browser gave no page session".to_string())?
            .to_string();
        Ok(())
    }
    fn read_message(&mut self) -> Result<Value, String> {
        loop {
            let Some(frame) = take_frame(&mut self.inbox, self.max_message)? else {
                self.read_more()?;
                continue;
            };
            if frame.opcode == OPCODE_CLOSE {
                return Err("browser closed the debugging connection".to_string());
            }
            if frame.opcode == OPCODE_PING {
                self.write_frame(OPCODE_PONG, &frame.payload)?;
                continue;
            }
            if frame.opcode == OPCODE_PONG {
                continue;
            }
            self.message.extend_from_slice(&frame.payload);
            if self.message.len() > self.max_message {
                return Err("browser message is over the size limit".to_string());
            }
            if frame.last {
                let message = std::mem::take(&mut self.message);
                return serde_json::from_slice(&message)
                    .map_err(|error| format!("browser sent invalid JSON: {error}"));
            }
        }
    }
    fn read_more(&mut self) -> Result<(), String> {
        self.budget.remaining()?;
        let mut chunk = [0u8; 16 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err("browser ended early".to_string()),
            Ok(read) => {
                self.inbox.extend_from_slice(&chunk[..read]);
                Ok(())
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Ok(())
            }
            Err(error) => Err(format!("browser connection failed: {error}")),
        }
    }
    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        self.stream
            .write_all(&masked_frame(opcode, payload))
            .map_err(|error| format!("browser connection failed: {error}"))
    }
}

// 1. Frames -------------------------------------------------------------------
fn masked_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    // 루프백 상대라 고정 마스크 (중간 프록시 캐시 오염 대상 없음)
    const MASK: [u8; 4] = [0x5A, 0x17, 0xC3, 0x6E];
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        length @ 0..=125 => frame.push(0x80 | length as u8),
        length @ 126..=0xFFFF => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(&MASK);
    let masked = payload
        .iter()
        .zip(MASK.iter().cycle())
        .map(|(byte, mask)| byte ^ mask);
    frame.extend(masked);
    frame
}
// 완성된 프레임 하나를 꺼내고, 덜 받았으면 None
fn take_frame(inbox: &mut Vec<u8>, max_payload: usize) -> Result<Option<Frame>, String> {
    let [first, second, ..] = inbox[..] else {
        return Ok(None);
    };
    let (length_bytes, short_length) = match second & 0x7F {
        126 => (2, 0),
        127 => (8, 0),
        length => (0, length as u64),
    };
    let Some(extended) = inbox.get(2..2 + length_bytes) else {
        return Ok(None);
    };
    let length = extended
        .iter()
        .fold(short_length, |total, byte| (total << 8) | *byte as u64);
    if length > max_payload as u64 {
        return Err("browser message is over the size limit".to_string());
    }
    let start = 2 + length_bytes;
    let end = start + length as usize;
    if inbox.len() < end {
        return Ok(None);
    }
    let payload = inbox[start..end].to_vec();
    inbox.drain(..end);
    Ok(Some(Frame {
        last: first & 0x80 != 0,
        opcode: first & 0x0F,
        payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    fn server_frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        match payload.len() {
            length @ 0..=125 => frame.push(length as u8),
            length => {
                frame.push(126);
                frame.extend_from_slice(&(length as u16).to_be_bytes());
            }
        }
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn frames_survive_every_split_point() {
        let long = vec![b'x'; 300];
        for payload in [b"".as_slice(), b"{}", &long] {
            let whole = server_frame(0x81, payload);
            for split in 0..whole.len() {
                let mut inbox = whole[..split].to_vec();
                assert_eq!(take_frame(&mut inbox, 1024).unwrap(), None, "{split}");
                assert_eq!(inbox.len(), split);
            }
            let mut inbox = whole;
            inbox.push(0x81);
            let frame = take_frame(&mut inbox, 1024).unwrap().unwrap();
            assert_eq!((frame.last, frame.opcode), (true, OPCODE_TEXT));
            assert_eq!(frame.payload, payload);
            assert_eq!(inbox, [0x81]);
        }
    }
    #[test]
    fn oversized_frame_is_refused_before_it_arrives() {
        let mut inbox = vec![0x81, 127, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(take_frame(&mut inbox, 1024).is_err());
    }
    #[test]
    fn client_frames_are_masked_at_each_length_form() {
        for (length, header) in [(5, 6), (126, 8), (70_000, 14)] {
            let payload = vec![b'a'; length];
            let frame = masked_frame(OPCODE_TEXT, &payload);
            assert_eq!(frame.len(), header + length);
            assert_eq!(frame[1] & 0x80, 0x80);
            assert_eq!(frame[header] ^ frame[header - 4], b'a');
        }
    }
    #[test]
    fn silent_browser_ends_with_the_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Instant::now();
        let outcome = DevTools::connect(port, "/x", &Budget::start(300), 1024);
        assert!(outcome.is_err_and(|error| error.contains("time limit")));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
