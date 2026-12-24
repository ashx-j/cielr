//! Lab only: the allocator that VARIANT names at build time.
use std::alloc::{GlobalAlloc, Layout, System};
const WHICH: &str = env!("VARIANT");
static DL: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;
pub struct Sw;
macro_rules! to { ($m:ident($($a:expr),*)) => { unsafe { match WHICH.as_bytes()[0] { b'z' => System.$m($($a),*), _ => DL.$m($($a),*) } } } }
unsafe impl GlobalAlloc for Sw {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { to!(alloc(l)) }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 { to!(alloc_zeroed(l)) }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { to!(dealloc(p, l)) }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 { to!(realloc(p, l, n)) }
}
