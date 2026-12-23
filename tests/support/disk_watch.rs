//! disk_watch.rs
//! tests::support::disk_watch
//!
//! Disk counterpart of the `stopwatch` control threads, for checks that wait on file operations.
//! While the operation runs, a control thread writes, closes, and deletes small files next to the test folder.
//! The worst excess it sees is how long the disk held such a step up at that moment (up to 6 s on a busy PC, with no scheduling delay).
//!

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(5);
const NORMAL_STEP: Duration = Duration::from_millis(50);

pub struct DiskWatch {
    stopped: Arc<AtomicBool>,
    control: JoinHandle<Duration>,
}
impl DiskWatch {
    pub fn start(test_dir: &Path) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let is_stopped = Arc::clone(&stopped);
        let test_dir = test_dir.to_path_buf();
        let control = thread::spawn(move || {
            let mut worst = Duration::ZERO;
            for step in 0u32.. {
                let file = test_dir.with_extension(format!("disk-{step}"));
                let started = Instant::now();
                fs::write(&file, "disk").unwrap();
                fs::remove_file(&file).unwrap();
                worst = worst.max(started.elapsed().saturating_sub(NORMAL_STEP));
                if is_stopped.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(TICK);
            }
            worst
        });
        Self { stopped, control }
    }
    // 시한에 더할 디스크 정지 시간
    pub fn stop(self) -> Duration {
        self.stopped.store(true, Ordering::Relaxed);
        self.control.join().unwrap()
    }
}
