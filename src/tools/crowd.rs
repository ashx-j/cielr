//! A trial: the rest of a walk on several threads, with its results in the order of the walk.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};

use super::walk::{Entry, Part, Walk};

/// Threads, and how many files the walk sees before the others start.
pub fn plan() -> (usize, usize) {
    let number = |name: &str| std::env::var(name).ok()?.parse().ok();
    (
        number("CIELR_TRIAL_THREADS").unwrap_or(1),
        number("CIELR_TRIAL_START").unwrap_or(300),
    )
}

enum Piece<F> {
    Found(F),
    Folder(usize),
}

struct State<F> {
    /// By their place in the output. The first one is next.
    parts: BTreeMap<Vec<u32>, (Part, usize)>,
    done: Vec<Option<Vec<Piece<F>>>>,
}

struct Crowd<'a, F, V> {
    walk: Walk,
    visit: &'a V,
    state: Mutex<State<F>>,
    changed: Condvar,
    stop: AtomicBool,
}

/// Gives `take` what `visit` finds, until it says `true`.
pub fn search<F: Send, V: Fn(&Entry, &mut Vec<u8>) -> Option<F> + Sync>(
    walk: &mut Walk,
    threads: usize,
    visit: &V,
    mut take: impl FnMut(F) -> bool,
) {
    let parts = walk.parts();
    let count = parts.len();
    let crowd = Crowd {
        walk: walk.empty(),
        visit,
        state: Mutex::new(State {
            parts: (parts.into_iter().enumerate())
                .map(|(at, part)| (vec![at as u32], (part, at)))
                .collect(),
            done: (0..count).map(|_| None).collect(),
        }),
        changed: Condvar::new(),
        stop: AtomicBool::new(false),
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            let work = || {
                let mut buffer = Vec::new();
                let mut state = crowd.state.lock().unwrap();
                while !crowd.stop.load(Relaxed) {
                    match state.parts.pop_first() {
                        Some((place, (part, id))) => {
                            drop(state);
                            crowd.run(place, part, id, &mut buffer);
                            state = crowd.state.lock().unwrap();
                        }
                        None => state = crowd.changed.wait(state).unwrap(),
                    }
                }
            };
            let _ = std::thread::Builder::new()
                .stack_size(crate::limits::THREAD_STACK)
                .spawn_scoped(scope, work);
        }
        let mut buffer = Vec::new();
        for id in 0..count {
            if crowd.take(id, &mut buffer, &mut take) {
                break;
            }
        }
        let state = crowd.state.lock().unwrap();
        crowd.stop.store(true, Relaxed);
        drop(state);
        crowd.changed.notify_all();
    });
}

impl<F: Send, V: Fn(&Entry, &mut Vec<u8>) -> Option<F> + Sync> Crowd<'_, F, V> {
    fn run(&self, place: Vec<u32>, part: Part, id: usize, buffer: &mut Vec<u8>) {
        let mut walk = self.walk.walk(part);
        let (mut pieces, mut folders) = (Vec::new(), Vec::new());
        while let Some(entry) = walk.next_entry() {
            if self.stop.load(Relaxed) {
                break;
            }
            let is_folder = entry.kind.is_dir();
            pieces.extend((self.visit)(&entry, buffer).map(Piece::Found));
            if is_folder {
                pieces.push(Piece::Folder(folders.len()));
                folders.push(walk.part());
            }
        }
        let mut state = self.state.lock().unwrap();
        let first = state.done.len();
        for piece in &mut pieces {
            if let Piece::Folder(at) = piece {
                *at += first;
            }
        }
        state.done[id] = Some(pieces);
        state.done.extend(folders.iter().map(|_| None));
        for (at, part) in folders.into_iter().enumerate() {
            let place = [&place[..], &[at as u32]].concat();
            state.parts.insert(place, (part, first + at));
        }
        drop(state);
        self.changed.notify_all();
    }

    fn take(&self, id: usize, buffer: &mut Vec<u8>, take: &mut impl FnMut(F) -> bool) -> bool {
        let mut state = self.state.lock().unwrap();
        let pieces = loop {
            if let Some(pieces) = state.done[id].take() {
                break pieces;
            }
            match state.parts.pop_first() {
                Some((place, (part, id))) => {
                    drop(state);
                    self.run(place, part, id, buffer);
                    state = self.state.lock().unwrap();
                }
                None => state = self.changed.wait(state).unwrap(),
            }
        };
        drop(state);
        pieces.into_iter().any(|piece| match piece {
            Piece::Found(found) => take(found),
            Piece::Folder(id) => self.take(id, buffer, take),
        })
    }
}

/// Where the time of a search goes, in ns, when `CIELR_TRIAL_SPLIT` names a file.
pub static SPLIT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub const NAMES: [&str; 6] = ["folders", "rule files", "rules", "open", "read", "close"];
static ON: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("CIELR_TRIAL_SPLIT").is_some());

pub fn timed<T>(what: usize, work: impl FnOnce() -> T) -> T {
    if !*ON {
        return work();
    }
    let start = std::time::Instant::now();
    let done = work();
    SPLIT[what].fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
    done
}

pub fn told(tool: &str, start: std::time::Instant) {
    use std::io::Write;
    let Some(file) = std::env::var_os("CIELR_TRIAL_SPLIT") else {
        return;
    };
    let all = start.elapsed().as_secs_f64() * 1e3;
    let mut line = format!("{{\"tool\": \"{tool}\", \"all\": {all:.3}");
    for (name, ns) in NAMES.iter().zip(&SPLIT) {
        line += &format!(", \"{name}\": {:.3}", ns.swap(0, Relaxed) as f64 / 1e6);
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)
        .unwrap();
    writeln!(file, "{line}}}").unwrap();
}
