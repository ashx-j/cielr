"""Puts a log of every allocation around a checkout's heap: logged.py <checkout>. Lab only."""
import sys
from pathlib import Path
src = Path(sys.argv[1]) / "src"
def swap(path, a, b):
    t = path.read_text(); assert t.count(a) == 1, (path, a, t.count(a)); path.write_text(t.replace(a, b))
swap(src / "main.rs", "static HEAP: heap::Heap = heap::Heap::new();", "static HEAP: heaplog::Logged = heaplog::Logged(heap::Heap::new());")
swap(src / "main.rs", "\nmod heap;\n", "\nmod heap;\n#[allow(warnings)]\nmod heaplog;\n")
swap(src / "main.rs", "fn main() -> ExitCode {\n", "fn main() -> ExitCode {\n    heaplog::start();\n")
(src / "heaplog.rs").write_text(r'''//! Lab only: writes each allocation with its callers to the file CIELR_HEAPLOG names.
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
pub struct Logged(pub crate::heap::Heap);
const FRAMES: usize = 40;
const WORDS: usize = FRAMES + 3;
const LEN: usize = 4 << 30;
static AT: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);
static TOP: AtomicUsize = AtomicUsize::new(0);
pub fn start() {
    unsafe {
        let name = libc::getenv(c"CIELR_HEAPLOG".as_ptr());
        if name.is_null() { return; }
        let fd = libc::open(name, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC, 0o600);
        libc::ftruncate(fd, LEN as i64);
        let base = libc::mmap(std::ptr::null_mut(), LEN, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_NORESERVE, fd, 0);
        libc::close(fd);
        TOP.store(name as usize, Ordering::Relaxed);
        BASE.store(base as usize, Ordering::Release);
    }
}
#[inline(always)]
fn put(op: u64, block: u64, trace: bool) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 { return; }
    let at = AT.fetch_add(1, Ordering::Relaxed);
    if (at + 1) * WORDS * 8 > LEN { return; }
    unsafe {
        let to = (base as *mut u64).add(at * WORDS);
        to.add(1).write(block);
        if trace {
            let mut bp: usize;
            let sp: usize;
            std::arch::asm!("mov {}, rbp", "mov {}, rsp", out(reg) bp, out(reg) sp);
            let mut low = sp;
            let top = TOP.load(Ordering::Relaxed);
            for n in 0..FRAMES {
                if bp < low || bp % 8 != 0 || bp > sp + (1 << 18) || (sp < top && top - sp < 8 << 20 && bp + 16 > top) { break; }
                let back = *((bp + 8) as *const usize);
                if back < 0x1000000 || back > 0x3000000 { break; }
                to.add(3 + n).write(back as u64);
                low = bp + 16;
                bp = *(bp as *const usize);
            }
        }
        (*(to as *const AtomicU64)).store(op, Ordering::Release);
    }
}
#[inline(always)]
fn made(block: *mut u8, size: usize, align: usize) -> *mut u8 {
    if !block.is_null() { put(1 | (align as u64) << 8 | (size as u64) << 24, block as u64, true); }
    block
}
unsafe impl GlobalAlloc for Logged {
    #[inline(never)]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { made(unsafe { self.0.alloc(l) }, l.size(), l.align()) }
    #[inline(never)]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 { made(unsafe { self.0.alloc_zeroed(l) }, l.size(), l.align()) }
    #[inline(never)]
    unsafe fn dealloc(&self, block: *mut u8, l: Layout) { put(2, block as u64, false); unsafe { self.0.dealloc(block, l) } }
    #[inline(never)]
    unsafe fn realloc(&self, block: *mut u8, l: Layout, size: usize) -> *mut u8 {
        put(2, block as u64, false);
        let new = unsafe { self.0.realloc(block, l, size) };
        if new.is_null() { return made(block, l.size(), l.align()).min(std::ptr::null_mut()); }
        made(new, size, l.align())
    }
}
''')
