//! stopwatch.rs
//! core::call::budget::stopwatch
//!
//! Test-only clock for "this must end on time" checks that gives the same verdict on a busy machine.
//! Control threads repeat a short sleep, a thread start, and a little work while the operation runs; the worst delay they see is how late such a step was at that moment.
//! A check adds time to its limit only in proportion to that delay, and never past a ceiling the test keeps below its wrong outcome.
//! An operation that never ends stops the whole test process with a message.
//! The integration tests include this file by path.
//!

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONTROLS: usize = 3;
const TICK: Duration = Duration::from_millis(5);
// 디버그 빌드 약 1ms
const WORK: u32 = 50_000;
// Windows 기본 타이머 해상도 포함
const NORMAL_TICK: Duration = Duration::from_millis(20);
// 대조 지연 대비 허용 배수 (전 코어 포화 실측 최대 0.9배)
const DELAY_SHARE: u32 = 3;
const HANG_LIMIT: Duration = Duration::from_secs(120);

// 1. Running measurement ------------------------------------------------------
pub struct Stopwatch {
    pub started: Instant,
    stopped: Arc<AtomicBool>,
    controls: Vec<JoinHandle<Duration>>,
}
impl Stopwatch {
    pub fn start() -> Self {
        let started = Instant::now();
        let stopped = Arc::new(AtomicBool::new(false));
        let controls = (0..CONTROLS)
            .map(|_| {
                let stopped = Arc::clone(&stopped);
                thread::spawn(move || {
                    let mut worst = Duration::ZERO;
                    // 첫 주기는 스레드 기동 지연 포함
                    let mut tick_started = started;
                    loop {
                        thread::sleep(TICK);
                        thread::spawn(|| {
                            std::hint::black_box((0..WORK).fold(0u32, u32::rotate_left))
                        })
                        .join()
                        .unwrap();
                        let now = Instant::now();
                        worst = worst.max((now - tick_started).saturating_sub(NORMAL_TICK));
                        tick_started = now;
                        // 끝나지 않는 대상 (출력 가로채기 우회)
                        if now - started > HANG_LIMIT {
                            let _ = writeln!(io::stderr(), "no end after {HANG_LIMIT:?}");
                            std::process::exit(101);
                        }
                        if stopped.load(Ordering::Relaxed) {
                            return worst;
                        }
                    }
                })
            })
            .collect();
        Self {
            started,
            stopped,
            controls,
        }
    }
    pub fn stop(self) -> Lap {
        let took = self.started.elapsed();
        self.stopped.store(true, Ordering::Relaxed);
        let delay = self
            .controls
            .into_iter()
            .map(|control| control.join().unwrap())
            .max()
            .unwrap_or_default();
        Lap { took, delay }
    }
}

// 2. Finished measurement -----------------------------------------------------
#[derive(Clone, Copy, Debug)]
pub struct Lap {
    pub took: Duration,
    // 같은 순간 대조 스레드의 최대 지연
    delay: Duration,
}
impl Lap {
    // 다른 시점부터 잰 시간도 같은 구간이면 판정 가능
    #[track_caller]
    pub fn check(&self, measured: Duration, limit: Duration, ceiling: Duration) {
        let allowed = (limit + self.delay * DELAY_SHARE).min(ceiling.max(limit));
        assert!(
            measured < allowed,
            "took {measured:?}, allowed {allowed:?} (limit {limit:?}, scheduling delay {:?})",
            self.delay
        );
    }
}
