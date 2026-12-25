//! Lab only: when the process read from the network, wrote to the client and used the pool.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub static ON: AtomicBool = AtomicBool::new(false);
static LOG: Mutex<Vec<(u64, u8, usize, usize)>> = Mutex::new(Vec::new());
static NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
static NEXT: Mutex<Option<&'static str>> = Mutex::new(None);
static ID: AtomicUsize = AtomicUsize::new(0);

fn now() -> u64 {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
pub fn hit(kind: u8, a: usize, b: usize) {
    if ON.load(Relaxed) {
        LOG.lock().unwrap().push((now(), kind, a, b));
    }
}
pub fn of<T>(_: &T) -> &'static str {
    std::any::type_name::<T>()
}
pub fn name(name: &'static str) {
    if ON.load(Relaxed) {
        *NEXT.lock().unwrap() = Some(name);
    }
}
pub fn pool<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(work: F) -> tokio::task::JoinHandle<R> {
    if !ON.load(Relaxed) {
        return tokio::task::spawn_blocking(work);
    }
    let name = NEXT.lock().unwrap().take().unwrap_or(std::any::type_name::<F>());
    let index = {
        let mut names = NAMES.lock().unwrap();
        names.iter().position(|n| *n == name).unwrap_or_else(|| {
            names.push(name);
            names.len() - 1
        })
    };
    let id = ID.fetch_add(1, Relaxed);
    hit(b'q', id, index);
    tokio::task::spawn_blocking(move || {
        hit(b'b', id, index);
        let result = work();
        hit(b'e', id, index);
        result
    })
}
pub fn start() {
    if std::env::var_os("CIELR_LAB").is_some() {
        LOG.lock().unwrap().reserve(1 << 17);
        ON.store(true, Relaxed);
    }
}
pub fn stop() {
    let Some(path) = std::env::var_os("CIELR_LAB") else { return };
    ON.store(false, Relaxed);
    let mut out = String::new();
    for (i, n) in NAMES.lock().unwrap().iter().enumerate() {
        out.push_str(&format!("n {i} {}\n", n.replace(' ', "")));
    }
    for (t, k, a, b) in LOG.lock().unwrap().iter() {
        out.push_str(&format!("{} {t} {a} {b}\n", *k as char));
    }
    let _ = std::fs::write(format!("{}.{}", path.to_string_lossy(), std::process::id()), out);
}
