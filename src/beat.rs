//! A steady tick, for checking by ear that the speakers agree.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::clock::now;
use crate::renderer::Shared;
use crate::ring::RATE;

const INTERVAL: i64 = (0.6 * RATE) as i64;
/// How far ahead of time ticks are written.
const LEAD_FRAMES: i64 = (1.5 * RATE) as i64;

/// Ticks until dropped.
pub struct Beat {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Beat {
    pub fn start(shared: Arc<Shared>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            let begin = shared.clock.get().frame_at(now()) as i64;
            shared.ring.restart_at(begin);
            while !stopping.load(Ordering::Relaxed) {
                let until = shared.clock.get().frame_at(now()) as i64 + LEAD_FRAMES;
                while shared.ring.end() < until {
                    let s = tick(shared.ring.end() - begin);
                    shared.ring.push(s, s);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for Beat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A short woodblock-like knock, higher on every fourth.
fn tick(frame: i64) -> f32 {
    let t = (frame % INTERVAL) as f64 / RATE;
    let pitch = if (frame / INTERVAL) % 4 == 0 { 1600.0 } else { 1100.0 };
    (0.7 * (-t * 90.0).exp() * (std::f64::consts::TAU * pitch * t).sin()) as f32
}
