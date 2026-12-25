//! Has the disk read cielR's own code all at once when it is not in memory yet, as at the first
//! start after a boot. Linux would read it in some 40 pieces, each when a function in it first runs.

use std::ptr::addr_of;

unsafe extern "C" {
    /// Where the program file starts in memory.
    static __executable_start: u8;
    /// Behind the constants and the functions that a session uses (`build.rs`).
    static cielr_sessions_end: u8;
}

/// A page on x86-64.
const PAGE: usize = 4096;

pub fn read_ahead() {
    let start = addr_of!(__executable_start).cast_mut();
    let length = addr_of!(cielr_sessions_end).addr() - start.addr();
    let last = start.wrapping_add((length - 1) / PAGE * PAGE).cast();
    let mut in_memory = 1;
    // SAFETY: both calls are about pages of the program file, and change none of them.
    unsafe {
        if libc::mincore(last, PAGE, &mut in_memory) == 0 && in_memory & 1 == 0 {
            libc::madvise(start.cast(), length, libc::MADV_WILLNEED);
        }
    }
}
