//! C's allocation functions over the same heap. musl reads folders, finds addresses and resolves
//! paths in memory of `malloc`. zig links one of its own, which holds 6 pages for that.
//!
//! zig's `strdup` uses zig's `malloc` whatever else is linked, so it is here too. So do `strndup`,
//! `aligned_alloc` and others that no library here calls. `scripts/one-malloc.ld` has the linker
//! refuse a program that does. It cannot see `malloc_usable_size`, so that one is here.

use std::alloc::{GlobalAlloc, Layout};
use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;

use super::ALIGN;
use crate::HEAP;

/// A block with room for its size in front of what C gets, which has C's largest alignment.
fn layout(size: usize) -> Option<Layout> {
    Layout::from_size_align(size.checked_add(ALIGN)?, ALIGN).ok()
}

/// Keeps `layout`'s size in the block. C gets what follows, or null and the reason.
unsafe fn hand_out(block: *mut u8, layout: Layout) -> *mut c_void {
    if block.is_null() {
        return no_memory();
    }
    unsafe {
        block.cast::<usize>().write(layout.size());
        block.add(ALIGN).cast()
    }
}

fn no_memory() -> *mut c_void {
    // SAFETY: errno is the thread's own.
    unsafe { *libc::__errno_location() = libc::ENOMEM };
    null_mut()
}

/// The block that `hand_out` made `memory` of.
unsafe fn block_of(memory: *mut c_void) -> (*mut u8, Layout) {
    unsafe {
        let block = memory.cast::<u8>().sub(ALIGN);
        let size = block.cast::<usize>().read();
        (block, Layout::from_size_align_unchecked(size, ALIGN))
    }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let Some(layout) = layout(size) else {
        return no_memory();
    };
    unsafe { hand_out(HEAP.alloc(layout), layout) }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(layout) = count.checked_mul(size).and_then(layout) else {
        return no_memory();
    };
    unsafe { hand_out(HEAP.alloc_zeroed(layout), layout) }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn realloc(memory: *mut c_void, size: usize) -> *mut c_void {
    if memory.is_null() {
        return unsafe { malloc(size) };
    }
    let Some(new) = layout(size) else {
        return no_memory();
    };
    unsafe {
        let (block, old) = block_of(memory);
        hand_out(HEAP.realloc(block, old, new.size()), new)
    }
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
    unsafe { block_of(memory).1.size() - ALIGN }
}
