//! C's allocation functions over the same heap. musl reads folders, finds addresses and resolves
//! paths in memory of `malloc`. zig links one of its own, which holds 6 pages for that.
//!
//! zig's `strdup` uses zig's `malloc` whatever else is linked, so it is here too. So do `strndup`,
//! `aligned_alloc` and others that no library here calls. `scripts/one-malloc.ld` has the linker
//! refuse a program that does. It cannot see `malloc_usable_size`, so that one is here. Rust's own
//! library calls `posix_memalign`, in code that only the release build leaves out.

use std::alloc::{GlobalAlloc, Layout};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::null_mut;

use super::ALIGN;
use crate::HEAP;

/// Has `make` make a block with room for its layout in front of what C gets, and keeps the layout there.
/// `align` is `ALIGN` or more. Returns null when there is no memory.
fn take(size: usize, align: usize, make: impl FnOnce(Layout) -> *mut u8) -> *mut c_void {
    const { assert!(size_of::<Layout>() <= ALIGN) };
    let whole = size.checked_add(align);
    let Some(layout) = whole.and_then(|whole| Layout::from_size_align(whole, align).ok()) else {
        return null_mut();
    };
    let block = make(layout);
    if block.is_null() {
        return null_mut();
    }
    // SAFETY: the block has `align` bytes in front of C's `size`.
    unsafe {
        let memory = block.add(align);
        memory.cast::<Layout>().sub(1).write(layout);
        memory.cast()
    }
}

/// The block that `take` made `memory` of.
unsafe fn block_of(memory: *mut c_void) -> (*mut u8, Layout) {
    unsafe {
        let layout = memory.cast::<Layout>().sub(1).read();
        (memory.cast::<u8>().sub(layout.align()), layout)
    }
}

/// Says why, when `memory` is null.
fn or_reason(memory: *mut c_void) -> *mut c_void {
    if memory.is_null() {
        // SAFETY: errno is the thread's own.
        unsafe { *libc::__errno_location() = libc::ENOMEM };
    }
    memory
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    or_reason(take(size, ALIGN, |layout| unsafe { HEAP.alloc(layout) }))
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    // No block has room for the largest size.
    let size = count.saturating_mul(size);
    or_reason(take(size, ALIGN, |layout| unsafe {
        HEAP.alloc_zeroed(layout)
    }))
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn realloc(memory: *mut c_void, size: usize) -> *mut c_void {
    if size == 0 {
        unsafe { free(memory) };
        return null_mut();
    }
    if memory.is_null() {
        return unsafe { malloc(size) };
    }
    let (block, old) = unsafe { block_of(memory) };
    or_reason(take(size, old.align(), |new| unsafe {
        HEAP.realloc(block, old, new.size())
    }))
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn free(memory: *mut c_void) {
    if !memory.is_null() {
        unsafe {
            let (block, layout) = block_of(memory);
            HEAP.dealloc(block, layout);
        }
    }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn strdup(text: *const c_char) -> *mut c_char {
    unsafe {
        let bytes = CStr::from_ptr(text).to_bytes_with_nul();
        let copy = malloc(bytes.len()).cast::<c_char>();
        if !copy.is_null() {
            copy.copy_from_nonoverlapping(text, bytes.len());
        }
        copy
    }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn malloc_usable_size(memory: *mut c_void) -> usize {
    if memory.is_null() {
        return 0;
    }
    let (_, layout) = unsafe { block_of(memory) };
    layout.size() - layout.align()
}

/// Leaves `errno` alone, as C wants it.
#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn posix_memalign(
    memory: *mut *mut c_void,
    align: usize,
    size: usize,
) -> c_int {
    if !align.is_power_of_two() || align < size_of::<*mut c_void>() {
        return libc::EINVAL;
    }
    let new = take(size, align.max(ALIGN), |layout| unsafe {
        HEAP.alloc(layout)
    });
    if new.is_null() {
        return libc::ENOMEM;
    }
    unsafe { memory.write(new) };
    0
}
