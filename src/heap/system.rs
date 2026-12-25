//! The memory calls of the heap. Miri knows few of them, so there the system's allocator stands in.

pub use calls::{empty, map, map_chunk, remap, unmap};

#[cfg(test)]
thread_local! {
    /// Whether Linux has no memory left for this thread.
    pub static FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether Linux refuses to take pages back from this thread.
    pub static LOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether Linux refuses to resize a mapping for this thread.
    pub static FIXED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn full() -> bool {
    #[cfg(test)]
    return FULL.get();
    #[cfg(not(test))]
    false
}

fn fixed() -> bool {
    #[cfg(test)]
    return FIXED.get();
    #[cfg(not(test))]
    false
}

/// Runs `call` and leaves `errno` as it was, whatever `call` does to it.
pub fn keep_errno<T>(call: impl FnOnce() -> T) -> T {
    // SAFETY: it is this thread's own, for as long as the thread lives.
    let errno = unsafe { libc::__errno_location() };
    let before = unsafe { *errno };
    let result = call();
    unsafe { *errno = before };
    result
}

#[cfg(not(miri))]
mod calls {
    use std::ptr::null_mut;

    use super::super::{CHUNK, PAGE};
    use super::{fixed, full, keep_errno};

    /// Maps zeroed memory at a multiple of `align`, or returns null.
    pub unsafe fn map(size: usize, align: usize) -> *mut u8 {
        let size = size.next_multiple_of(PAGE);
        // Linux gives a multiple of `PAGE`. For a larger one, what is too much goes back. With 1 page
        // more, a chunk's mapping would have 2 MiB, which Linux puts where a huge page fits. The next
        // thread's stack would then end there, and take one.
        let extra = align.saturating_sub(PAGE);
        if full() {
            return null_mut();
        }
        keep_errno(|| unsafe {
            let start = libc::mmap(
                null_mut(),
                size + extra,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if start == libc::MAP_FAILED {
                return null_mut();
            }
            let before = start.addr().next_multiple_of(align) - start.addr();
            let (aligned, after) = (start.byte_add(before), start.byte_add(before + size));
            if before > 0 {
                libc::munmap(start, before);
            }
            if extra > before {
                libc::munmap(after, extra - before);
            }
            aligned.cast()
        })
    }

    /// Maps a zeroed chunk, or returns null.
    pub unsafe fn map_chunk() -> *mut u8 {
        unsafe {
            let chunk = map(CHUNK, CHUNK);
            if !chunk.is_null() {
                // Where Linux uses huge pages on its own, 1 byte would take 2 MiB.
                keep_errno(|| libc::madvise(chunk.cast(), CHUNK, libc::MADV_NOHUGEPAGE));
            }
            chunk
        }
    }

    pub unsafe fn unmap(start: *mut u8, size: usize, _align: usize) {
        keep_errno(|| unsafe { libc::munmap(start.cast(), size.next_multiple_of(PAGE)) });
    }

    /// Resizes a mapping that may move, or returns null and leaves it as it is.
    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        let (old, new) = (old.next_multiple_of(PAGE), new.next_multiple_of(PAGE));
        if full() || fixed() {
            return null_mut();
        }
        let moved =
            keep_errno(|| unsafe { libc::mremap(start.cast(), old, new, libc::MREMAP_MAYMOVE) });
        if moved == libc::MAP_FAILED {
            return null_mut();
        }
        moved.cast()
    }

    /// Gives the memory of pages back to Linux. They stay mapped and are zero from then on. False when
    /// Linux refuses, as it does for locked memory, and they are as they were.
    pub unsafe fn empty(start: *mut u8, size: usize) -> bool {
        #[cfg(test)]
        if super::LOCKED.get() {
            return false;
        }
        keep_errno(|| unsafe { libc::madvise(start.cast(), size, libc::MADV_DONTNEED) == 0 })
    }
}

#[cfg(miri)]
mod calls {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ptr::{null_mut, with_exposed_provenance_mut};

    use super::super::{CHUNK, PAGE};
    use super::{fixed, full};

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size.next_multiple_of(PAGE), align.max(PAGE)).unwrap()
    }

    pub unsafe fn map(size: usize, align: usize) -> *mut u8 {
        if full() {
            return null_mut();
        }
        let start = unsafe { System.alloc_zeroed(layout(size, align)) };
        start.expose_provenance();
        start
    }

    pub unsafe fn map_chunk() -> *mut u8 {
        unsafe { map(CHUNK, CHUNK) }
    }

    /// The caller's pointer may be valid for its block alone, which ends before the mapping does.
    pub unsafe fn unmap(start: *mut u8, size: usize, align: usize) {
        let start = with_exposed_provenance_mut(start.addr());
        unsafe { System.dealloc(start, layout(size, align)) }
    }

    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        if full() || fixed() {
            return null_mut();
        }
        let start = with_exposed_provenance_mut(start.addr());
        let new = new.next_multiple_of(PAGE);
        let moved = unsafe { System.realloc(start, layout(old, PAGE), new) };
        moved.expose_provenance();
        moved
    }

    /// Refuses, since a write would be one to a block that is still being dropped.
    pub unsafe fn empty(_start: *mut u8, _size: usize) -> bool {
        false
    }
}
