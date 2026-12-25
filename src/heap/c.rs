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

/// A block with room for its layout in front of what C gets. `align` is `ALIGN` or more.
fn layout(size: usize, align: usize) -> Option<Layout> {
    const { assert!(size_of::<Layout>() <= ALIGN) };
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

/// Keeps `layout` in the block. C gets what follows, or null and the reason.
unsafe fn hand_out(block: *mut u8, layout: Layout) -> *mut c_void {
    if block.is_null() {
        return no_memory();
    }
    unsafe {
        let memory = block.add(layout.align());
        memory.cast::<Layout>().sub(1).write(layout);
        memory.cast()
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
        let layout = memory.cast::<Layout>().sub(1).read();
        (memory.cast::<u8>().sub(layout.align()), layout)
    }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let Some(layout) = layout(size, ALIGN) else {
        return no_memory();
    };
    unsafe { hand_out(HEAP.alloc(layout), layout) }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(layout) = count.checked_mul(size).and_then(|size| layout(size, ALIGN)) else {
        return no_memory();
    };
    unsafe { hand_out(HEAP.alloc_zeroed(layout), layout) }
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn realloc(memory: *mut c_void, size: usize) -> *mut c_void {
    if memory.is_null() {
        return unsafe { malloc(size) };
    }
    unsafe {
        let (block, old) = block_of(memory);
        let Some(new) = layout(size, old.align()) else {
            return no_memory();
        };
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
    let (_, layout) = unsafe { block_of(memory) };
    layout.size() - layout.align()
}

#[cfg_attr(target_env = "musl", unsafe(no_mangle))]
pub unsafe extern "C" fn posix_memalign(
    memory: *mut *mut c_void,
    align: usize,
    size: usize,
) -> c_int {
    if !align.is_power_of_two() {
        return libc::EINVAL;
    }
    let Some(layout) = layout(size, align.max(ALIGN)) else {
        return libc::ENOMEM;
    };
    unsafe {
        let new = hand_out(HEAP.alloc(layout), layout);
        if new.is_null() {
            return libc::ENOMEM;
        }
        memory.write(new);
    }
    0
}
