//! fake_server.rs
//! core::redis::fake_server
//!
//! Test-only loopback Redis server: replays prepared replies and records each received argv.
//! A `None` reply sends nothing for that command; the server runs until the client closes.
//!

use crate::core::call::budget::loopback::accept_client;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

// 1. Fake Redis server --------------------------------------------------------
pub(crate) fn spawn_fake_redis(
    replies: Vec<Option<Vec<u8>>>,
) -> (u16, JoinHandle<Vec<Vec<Vec<u8>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        // 1. 명령 한 건 읽기 (EOF, 형식 오류 = None)
        let read_command = |reader: &mut BufReader<TcpStream>| -> Option<Vec<Vec<u8>>> {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
            let mut argv = Vec::with_capacity(count);
            for _ in 0..count {
                line.clear();
                reader.read_line(&mut line).ok()?;
                let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
                let mut arg = vec![0; len + 2];
                reader.read_exact(&mut arg).ok()?;
                arg.truncate(len);
                argv.push(arg);
            }
            Some(argv)
        };

        // 2. 수신 기록 및 응답 재생
        let stream = accept_client(&listener).expect("no client connected");
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut replies = replies.into_iter();
        let mut commands = Vec::new();
        while let Some(argv) = read_command(&mut reader) {
            commands.push(argv);
            if let Some(Some(reply)) = replies.next()
                && writer.write_all(&reply).is_err()
            {
                break;
            }
        }
        commands
    });
    (port, server)
}
// 응답 없는 서버 (첫 명령 수신 신호, 연결이 닫히면 채널 종료)
pub(crate) fn spawn_silent_redis() -> (u16, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (command_tx, commands) = mpsc::channel();
    thread::spawn(move || {
        let mut stream = accept_client(&listener).expect("no client connected");
        let mut command = [0u8; 256];
        while matches!(stream.read(&mut command), Ok(read) if read > 0) {
            let _ = command_tx.send(());
        }
    });
    (port, commands)
}
// 첫 명령 뒤 100 ms 당 1바이트 응답 (300초 분량)
pub(crate) fn spawn_trickling_redis() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut stream = accept_client(&listener).expect("no client connected");
        let mut command = [0u8; 256];
        // 명령 없이 끝난 연결
        if !matches!(stream.read(&mut command), Ok(read) if read > 0) {
            return;
        }
        for byte in format!("$3000\r\n{}\r\n", "a".repeat(3_000)).bytes() {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    });
    port
}
