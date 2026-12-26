//! Lab only: when each step of a request ran and what its parts cost.
use std::cell::UnsafeCell;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
pub const READ: usize = 0;
pub const MOVE: usize = 1;
pub const SUM: usize = 2;
pub const SEAL: usize = 3;
pub const SOCKET: usize = 4;
pub const ENCODE: usize = 5;
pub const BYTES: usize = 6;
pub const WRITES: usize = 7;
pub const READS: usize = 8;
pub const PASSES: usize = 9;
pub static PARTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static MARKS: Mutex<Vec<(&str, u64, u64)>> = Mutex::new(Vec::new());
static OUT: Mutex<Option<std::fs::File>> = Mutex::new(None);
fn clock(which: i32) -> u64 {
    let mut t = UnsafeCell::new(libc::timespec { tv_sec: 0, tv_nsec: 0 });
    unsafe { libc::clock_gettime(which, t.get()) };
    let t = t.get_mut();
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
pub fn tick() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }
pub fn add(part: usize, since: u64) { PARTS[part].fetch_add(tick() - since, Relaxed); }
pub fn count(part: usize, n: usize) { PARTS[part].fetch_add(n as u64, Relaxed); }
pub fn start() {
    if let Some(path) = std::env::var_os("CIELR_TRACE") {
        *OUT.lock().unwrap() = std::fs::File::options().create(true).append(true).open(path).ok();
        MARKS.lock().unwrap().reserve(4096);
    }
}
pub fn mark(name: &'static str) {
    if OUT.lock().unwrap().is_some() {
        MARKS.lock().unwrap().push((name, clock(libc::CLOCK_MONOTONIC), clock(libc::CLOCK_THREAD_CPUTIME_ID)));
    }
}
/// Writes what was seen since the last call. Runs after an answer's head came.
pub fn flush() {
    let mut out = OUT.lock().unwrap();
    let Some(out) = out.as_mut() else { return };
    let marks = std::mem::take(&mut *MARKS.lock().unwrap());
    let parts: Vec<u64> = PARTS.iter().map(|part| part.swap(0, Relaxed)).collect();
    let marks: Vec<_> = marks.iter().map(|(n, m, c)| serde_json::json!([n, m, c])).collect();
    let _ = writeln!(out, "{}", serde_json::json!({"marks": marks, "parts": parts, "tsc": tick(), "mono": clock(libc::CLOCK_MONOTONIC)}));
}
