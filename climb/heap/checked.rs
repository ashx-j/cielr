//! cielR's heap with a check around every call. Only for the lab: `apply.py` puts it into a checkout of a candidate, which
//! nobody ships. It stops the process with a message and a backtrace on
//! - a call that changed `errno`, as musl's allocator never does when it works,
//! - a byte written to a block after it was freed, seen when the memory is given out again,
//! - a byte written past the end of a block, seen when it is freed or resized,
//! - `alloc_zeroed` memory that is not zero, also in pages that went back to Linux before,
//! - a free or a resize with another size or alignment than the block has, or of what is no block,
//! - a wrong alignment, also below the 16 bytes that malloc always gives,
//! - a call in a child between fork and exec, or in a signal handler amid another call.
//!
//! `alloc` memory is full of `NEW`, so code that reads what it never wrote behaves differently, and freed memory is full of
//! `FREED`. With CHECKED_HEAP_LOG=<file> each process adds a line with its counts at its end.
use std::alloc::{GlobalAlloc, Layout};
use std::backtrace::Backtrace;
use std::cell::{Cell, UnsafeCell};
use std::ffi::CStr;
use std::fmt::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::*};

const NEW: u8 = 0xa5;
const FREED: u8 = 0xde;
const PAGE: usize = 4096;
/// Above it a block is a mapping of its own, which is new each time.
const LARGEST_RUN: usize = 64 * PAGE;
const SHARDS: usize = 64;
/// Half of them get used. A test has over 500,000 blocks at once.
const SLOTS: usize = 1 << 16;
/// Reports also go here, since a client may throw the standard error away.
const REPORTS: &CStr = c"/tmp/checked-heap.txt";

type Entry = (usize, usize, usize);
/// The address, size and alignment of live blocks.
struct Shard { busy: AtomicBool, count: UnsafeCell<usize>, slots: UnsafeCell<[Entry; SLOTS]> }
unsafe impl Sync for Shard {}
/// All zero, so that it takes no room in the binary.
static LIVE: [Shard; SHARDS] = [const { Shard { busy: AtomicBool::new(false), count: UnsafeCell::new(0), slots: UnsafeCell::new([(0, 0, 0); SLOTS]) } }; SHARDS];
pub struct Checked { heap: crate::heap::Heap }

static PID: AtomicI32 = AtomicI32::new(0);
static DYING: AtomicBool = AtomicBool::new(false);
/// Takes, zeroed takes, those of whole pages, resizes, frees, and takes of memory that was used before.
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// For the self test: 1 ruins errno inside a call, 2 dirties zeroed memory.
pub static PLANT: AtomicUsize = AtomicUsize::new(0);
thread_local! { static INSIDE: Cell<bool> = const { Cell::new(false) }; }

fn errno() -> *mut i32 { unsafe { libc::__errno_location() } }

/// Writes to the standard error and to `REPORTS`.
struct Report(i32);
impl Report {
    fn new() -> Report { Report(unsafe { libc::open(REPORTS.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC, 0o666) }) }
}
impl Write for Report {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for file in [2, self.0] { unsafe { libc::write(file, text.as_ptr().cast(), text.len()) }; }
        Ok(())
    }
}
/// Memory for a report, zero and never freed. It is not libc's, because a candidate may give libc cielR's heap for its malloc.
fn spare(layout: Layout) -> *mut u8 {
    const BYTES: usize = 512 << 20;
    struct Spare(UnsafeCell<[u8; BYTES]>);
    unsafe impl Sync for Spare {}
    static SPARE: Spare = Spare(UnsafeCell::new([0; BYTES]));
    static USED: AtomicUsize = AtomicUsize::new(0);
    let from = USED.fetch_add(layout.size() + layout.align(), Relaxed);
    if from + layout.size() + layout.align() > BYTES { return std::ptr::null_mut() }
    let at = unsafe { SPARE.0.get().cast::<u8>().add(from) };
    unsafe { at.add(at.align_offset(layout.align())) }
}
/// `trace` is false where only async-signal-safe calls are allowed.
#[cold]
#[inline(never)]
fn die(trace: bool, what: fmt::Arguments) -> ! {
    if DYING.swap(true, SeqCst) { loop { unsafe { libc::pause() }; } }
    let mut report = Report::new();
    let _ = writeln!(report, "CHECKED HEAP: {what}");
    // From here on every call gets `spare` memory, so this needs none of the heap's locks.
    if trace { let _ = writeln!(report, "{}", Backtrace::force_capture()); }
    unsafe { libc::abort() }
}

extern "C" fn log() {
    let name = unsafe { libc::getenv(c"CHECKED_HEAP_LOG".as_ptr()) };
    if name.is_null() { return }
    struct Line([u8; 256], usize);
    impl Write for Line {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let end = (self.1 + text.len()).min(256);
            self.0[self.1..end].copy_from_slice(&text.as_bytes()[..end - self.1]);
            self.1 = end;
            Ok(())
        }
    }
    let mut line = Line([0; 256], 0);
    let [takes, zeroed, pages, resizes, frees, reused] = COUNTS.each_ref().map(|count| count.load(Relaxed));
    let _ = writeln!(line, "takes {takes} zeroed {zeroed} of-them-pages {pages} resizes {resizes} frees {frees} takes-of-used-memory {reused}");
    unsafe {
        let file = libc::open(name, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND, 0o666);
        libc::write(file, line.0.as_ptr().cast(), line.1);
        libc::close(file);
    }
}

/// Held during a call. Everything the checks do leaves `errno` alone too.
struct Inside(i32);
impl Inside {
    fn new() -> Inside {
        let before = unsafe { *errno() };
        let pid = unsafe { libc::getpid() };
        match PID.compare_exchange(0, pid, SeqCst, SeqCst) {
            Ok(_) => { unsafe { libc::atexit(log) }; }
            Err(first) if first != pid => die(false, format_args!("used in a child before exec")),
            Err(_) => {}
        }
        if INSIDE.replace(true) { die(false, format_args!("a call amid another one of the same thread, as from a signal handler")) }
        Inside(before)
    }
}
impl Drop for Inside {
    fn drop(&mut self) { INSIDE.set(false); unsafe { *errno() = self.0 } }
}
/// Runs a call of the heap itself.
fn kept<R>(what: &str, act: impl FnOnce() -> R) -> R {
    unsafe { *errno() = 4242 };
    let got = act();
    if PLANT.load(Relaxed) == 1 { unsafe { *errno() = libc::EAGAIN } }
    let now = unsafe { *errno() };
    if now != 4242 { die(true, format_args!("{what} changed errno to {now}")) }
    got
}

fn room(size: usize, align: usize) -> usize { crate::heap::room(size, align) }
unsafe fn fill(at: *mut u8, from: usize, to: usize, with: u8) {
    if from < to { unsafe { at.add(from).write_bytes(with, to - from) } }
}
/// Free memory is `FREED`, or zero where Linux gave the page. Both in whole pieces of 16 bytes, since every block is.
unsafe fn untouched(at: *mut u8, from: usize, to: usize) {
    let mut used = false;
    for i in (from.next_multiple_of(16)..to).step_by(16) {
        let piece = unsafe { at.add(i).cast::<u128>().read() };
        if piece == u128::from_ne_bytes([FREED; 16]) { used = true }
        else if piece != 0 { die(true, format_args!("written after it was freed: {:02x?} at byte {i} of {at:p}, now given out for {to} bytes", piece.to_ne_bytes())) }
    }
    if used { COUNTS[5].fetch_add(1, Relaxed); }
}
/// The end of a block's memory, which its owner did not ask for, still has to be `NEW`.
unsafe fn within(at: *mut u8, layout: Layout, room: usize) {
    for i in layout.size()..room {
        if unsafe { *at.add(i) } != NEW { die(true, format_args!("written past the end: byte {i} of {at:p}, which has {} bytes", layout.size())) }
    }
}
/// `apply.py` calls it in the heap's `realloc`, right before a block that moved is freed.
pub unsafe fn moved(at: *mut u8, size: usize, align: usize) {
    let room = room(size, align);
    if room <= LARGEST_RUN && align <= PAGE { unsafe { fill(at, 0, room, FREED) } }
}

impl Checked {
    pub const fn new() -> Checked {
        Checked { heap: crate::heap::Heap::new() }
    }
    fn shard<R>(&self, at: usize, act: impl FnOnce(&mut usize, &mut [Entry; SLOTS], usize) -> R) -> R {
        let hash = (at >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let shard = &LIVE[hash >> 58];
        while shard.busy.swap(true, Acquire) { unsafe { libc::sched_yield() }; }
        let got = act(unsafe { &mut *shard.count.get() }, unsafe { &mut *shard.slots.get() }, Self::home(at));
        shard.busy.store(false, Release);
        got
    }
    fn home(at: usize) -> usize { (at >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (58 - SLOTS.ilog2()) & (SLOTS - 1) }
    fn add(&self, at: *mut u8, layout: Layout) {
        let align = layout.align().max(16);
        if !at.addr().is_multiple_of(align) { die(true, format_args!("{at:p} is no multiple of {align}")) }
        let fault = self.shard(at.addr(), |count, slots, mut i| {
            if *count > SLOTS / 2 { return Some("too many blocks for the table of the checks") }
            while slots[i].0 != 0 { if slots[i].0 == at.addr() { return Some("a live block was given out again") } i = (i + 1) % SLOTS }
            slots[i] = (at.addr(), layout.size(), layout.align());
            *count += 1;
            None
        });
        if let Some(fault) = fault { die(true, format_args!("{fault}: {at:p}")) }
    }
    fn remove(&self, at: *mut u8, layout: Layout) {
        let was = self.shard(at.addr(), |count, slots, mut i| {
            while slots[i].0 != at.addr() { if slots[i].0 == 0 { return None } i = (i + 1) % SLOTS }
            let was = slots[i];
            let mut hole = i;
            loop {
                i = (i + 1) % SLOTS;
                if slots[i].0 == 0 { break }
                let home = Self::home(slots[i].0);
                if (i + SLOTS - home) % SLOTS >= (i + SLOTS - hole) % SLOTS { slots[hole] = slots[i]; hole = i }
            }
            slots[hole] = (0, 0, 0);
            *count -= 1;
            Some(was)
        });
        match was {
            None => die(true, format_args!("freed or resized, but not live: {at:p} with {layout:?}")),
            Some((_, size, align)) if (size, align) != (layout.size(), layout.align()) => die(true, format_args!("freed or resized as {layout:?}, but taken with size {size} and align {align}")),
            Some(_) => {}
        }
    }
}

unsafe impl GlobalAlloc for Checked {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if DYING.load(Relaxed) { return spare(layout) }
        let _inside = Inside::new();
        if layout.size() == 0 { die(true, format_args!("a block of size 0")) }
        COUNTS[0].fetch_add(1, Relaxed);
        let at = kept("alloc", || unsafe { self.heap.alloc(layout) });
        if !at.is_null() {
            self.add(at, layout);
            let room = room(layout.size(), layout.align());
            unsafe { untouched(at, 0, room); fill(at, 0, room, NEW) }
        }
        at
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if DYING.load(Relaxed) { return spare(layout) }
        let _inside = Inside::new();
        if layout.size() == 0 { die(true, format_args!("a block of size 0")) }
        let at = kept("alloc_zeroed", || unsafe { self.heap.alloc_zeroed(layout) });
        if !at.is_null() {
            self.add(at, layout);
            let room = room(layout.size(), layout.align());
            COUNTS[1].fetch_add(1, Relaxed);
            if room.is_multiple_of(PAGE) { COUNTS[2].fetch_add(1, Relaxed); }
            if PLANT.load(Relaxed) == 2 { unsafe { *at.add(layout.size() - 1) = 1 } }
            if let Some(i) = unsafe { std::slice::from_raw_parts(at, layout.size()) }.iter().position(|byte| *byte != 0) { die(true, format_args!("alloc_zeroed is not zero at byte {i} of {}", layout.size())) }
            unsafe { fill(at, layout.size(), room, NEW) }
        }
        at
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if DYING.load(Relaxed) { return }
        let _inside = Inside::new();
        COUNTS[4].fetch_add(1, Relaxed);
        self.remove(at, layout);
        unsafe {
            within(at, layout, room(layout.size(), layout.align()));
            moved(at, layout.size(), layout.align());
            kept("dealloc", || self.heap.dealloc(at, layout));
        }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if DYING.load(Relaxed) {
            let new = spare(unsafe { Layout::from_size_align_unchecked(size, layout.align()) });
            if !new.is_null() { unsafe { new.copy_from_nonoverlapping(at, size.min(layout.size())) } }
            return new;
        }
        let _inside = Inside::new();
        if size == 0 { die(true, format_args!("a resize to size 0")) }
        COUNTS[3].fetch_add(1, Relaxed);
        let (align, old) = (layout.align(), layout.size());
        let (before, after) = (room(old, align), room(size, align));
        let pages = |room: usize| room > crate::heap::LARGEST_BLOCK && room <= LARGEST_RUN && align <= PAGE;
        self.remove(at, layout);
        unsafe {
            within(at, layout, before);
            // The pages a run gives back when it shrinks where it is.
            if after < before && pages(before) && pages(after) { fill(at, after, before, FREED) }
            let new = kept("realloc", || self.heap.realloc(at, layout, size));
            if new.is_null() { self.add(at, layout); return new }
            self.add(new, Layout::from_size_align_unchecked(size, align));
            if size > old {
                // Where the block stays, or its mapping moves, its old end came along.
                let mapping = before > LARGEST_RUN && after > LARGEST_RUN && align <= PAGE;
                untouched(new, if new == at || mapping { before } else { old }, after);
            }
            fill(new, old.min(size), after, NEW);
            new
        }
    }
}
