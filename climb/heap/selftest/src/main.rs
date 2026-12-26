//! Shows that every check of the checking heap finds its fault, and that correct code passes. Each case is a process of its own.
#![allow(warnings)]
mod checked;
mod heap;
mod limits;
use std::alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc};
use std::hint::black_box;
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};
use std::sync::atomic::Ordering::SeqCst;

#[global_allocator]
static HEAP: checked::Checked = checked::Checked::new();

const CASES: [(&str, &str); 14] = [
    ("fine", ""), ("errno", "alloc changed errno"), ("dirty", "alloc_zeroed is not zero"), ("after-free", "written after it was freed"),
    ("after-free-zero", "written after it was freed"), ("after-free-pages", "written after it was freed"), ("after-move", "written after it was freed"),
    ("after-shrink", "written after it was freed"), ("past-end", "written past the end"), ("past-end-resize", "written past the end"),
    ("layout", "but taken with size"), ("align", "but taken with size"), ("twice", "but not live"), ("child", "in a child before exec"),
];

fn l(size: usize) -> Layout { Layout::from_size_align(size, 8).unwrap() }

/// Correct use by 6 threads, with all kinds of sizes, pages that go back to Linux in between, and turns that hold and release them.
fn fine() {
    std::thread::scope(|scope| for seed in 1..7u64 {
        scope.spawn(move || {
            let mut r = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut below = |end: usize| { r ^= r << 13; r ^= r >> 7; r ^= r << 17; (r >> 16) as usize % end };
            let mut all: Vec<Vec<u8>> = Vec::new();
            let mut turn = false;
            for i in 0..300_000 {
                let kind = below(6);
                let size = 1 + below([60, 600, 600, 5000, 40_000, 300_000][kind]);
                match below(8) {
                    0..=2 if all.len() < 300 => all.push(vec![0; size]),
                    3 if all.len() < 300 => { let mut v = Vec::with_capacity(size); v.push(1); all.push(v) }
                    4 | 5 if !all.is_empty() => { let at = below(all.len()); let v = &mut all[at]; v.reserve(size); let len = v.len().min(size); v.truncate(len); if size % 2 == 0 { v.shrink_to_fit() } }
                    _ if !all.is_empty() => { let at = below(all.len()); all.swap_remove(at); }
                    _ => {}
                }
                if below(500) == 0 { if !turn { HEAP.hold() } else if size % 2 == 0 { HEAP.release() } else { HEAP.pause() } turn = !turn }
                if i % 30_000 == 0 { all.clear() }
            }
            if turn { HEAP.release() }
        });
    });
    unsafe {
        let new = black_box(alloc(l(100)));
        assert!(std::slice::from_raw_parts(new, 100).iter().all(|byte| *byte == 0xa5), "new memory has its pattern");
        *libc::__errno_location() = 13;
        dealloc(new, l(100));
        assert_eq!(*libc::__errno_location(), 13);
    }
}

unsafe fn case(name: &str) {
    unsafe {
        let take = |size| black_box(alloc(l(size)));
        // Keeps the slab and the chunk of what comes next.
        let _near = (take(100), take(20_000));
        match name {
            "fine" => fine(),
            "errno" => { checked::PLANT.store(1, SeqCst); take(100); }
            "dirty" => { checked::PLANT.store(2, SeqCst); black_box(alloc_zeroed(l(20_000))); }
            "after-free" => { let a = take(100); dealloc(a, l(100)); a.add(50).write_volatile(1); take(100); }
            "after-free-zero" => { let a = take(100); dealloc(a, l(100)); a.add(16).cast::<u64>().write_volatile(0); take(100); }
            "after-free-pages" => { let a = take(30_000); dealloc(a, l(30_000)); a.add(29_999).write_volatile(1); take(30_000); }
            "after-move" => { let a = take(100); black_box(realloc(a, l(100), 3000)); a.write_volatile(1); take(100); }
            "after-shrink" => { let a = take(40_000); black_box(realloc(a, l(40_000), 20_000)); a.add(39_000).write_volatile(1); for _ in 0..9 { take(5000); } }
            "past-end" => { let a = take(100); a.add(100).write_volatile(1); dealloc(a, l(100)); }
            "past-end-resize" => { let a = take(100); a.add(105).write_volatile(1); black_box(realloc(a, l(100), 200)); }
            "layout" => { let a = take(100); dealloc(a, l(101)); }
            "align" => { let a = take(100); dealloc(a, Layout::from_size_align(100, 4).unwrap()); }
            "twice" => { let a = take(100); dealloc(a, l(100)); dealloc(a, l(100)); }
            "child" => { Command::new("true").pre_exec(|| { drop(black_box(vec![1u8; 100])); Ok(()) }).status(); }
            _ => unreachable!(),
        }
    }
}

fn main() {
    if let Some(name) = std::env::args().nth(1) { unsafe { case(&name) } return }
    let mut wrong = 0;
    for (name, want) in CASES {
        let run = Command::new("/proc/self/exe").arg(name).output().unwrap();
        let said = String::from_utf8_lossy(&run.stderr);
        let right = if want.is_empty() { run.status.success() && said.is_empty() } else { said.contains(want) && (name == "child" || !run.status.success()) };
        let placed = want.is_empty() || name == "child" || said.contains("src/main.rs:");
        if !right || !placed { wrong += 1; println!("{name}: WRONG, {} and it said:\n{said}", run.status) } else { println!("{name}: found as it should") }
    }
    exit(wrong)
}
