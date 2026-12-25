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
    /// Whether Linux refuses to unmap anything for this thread.
    #[cfg(not(miri))]
    pub static STUCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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

#[cfg(not(miri))]
fn stuck() -> bool {
    #[cfg(test)]
    return STUCK.get();
    #[cfg(not(test))]
    false
}

/// Unmaps what a mapping of `size + extra` bytes has too much for its first multiple of `align`, and
/// returns that place.
pub unsafe fn trim(
    start: *mut u8,
    size: usize,
    extra: usize,
    align: usize,
    unmap: impl Fn(*mut u8, usize),
) -> *mut u8 {
    let before = start.addr().next_multiple_of(align) - start.addr();
    // Rust allows no arithmetic with a pointer to memory that is unmapped, so it all comes first.
    // SAFETY: both are in the caller's mapping or at its end.
    let (place, end) = unsafe { (start.add(before), start.add(before + size)) };
    if before > 0 {
        unmap(start, before);
    }
    if extra > before {
        unmap(end, extra - before);
    }
    place
}

/// Runs `call` and leaves `errno` as it was, whatever `call` does to it.
pub fn keep_errno<T>(call: impl FnOnce() -> T) -> T {
    // SAFETY: `errno` is this thread's own, for as long as the thread lives.
    unsafe {
        let errno = libc::__errno_location();
        let before = *errno;
        let result = call();
        *errno = before;
        result
    }
}

pub fn in_main_thread() -> bool {
    // SAFETY: both only read this thread's ids.
    unsafe { libc::gettid() == libc::getpid() }
}

#[cfg(not(miri))]
mod calls {
    use std::ptr::null_mut;

    use super::super::{CHUNK, PAGE};
    use super::{fixed, full, keep_errno, stuck, trim};

    /// Maps zeroed memory at a multiple of `align`, or returns null.
    pub fn map(size: usize, align: usize) -> *mut u8 {
        let size = size.next_multiple_of(PAGE);
        // Linux gives a multiple of `PAGE`. For a larger one, what is too much goes back. With 1 page
        // more, a chunk's mapping would have 2 MiB, which Linux puts where a huge page fits. The next
        // thread's stack would then end there, and take one.
        let extra = align.saturating_sub(PAGE);
        if full() {
            return null_mut();
        }
        // SAFETY: Linux picks a free place, and only what is too much of it is unmapped again.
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
            trim(start.cast(), size, extra, align, |start, size| {
                libc::munmap(start.cast(), size);
            })
        })
    }

    /// Maps a zeroed chunk, or returns null.
    pub fn map_chunk() -> *mut u8 {
        let chunk = map(CHUNK, CHUNK);
        if !chunk.is_null() {
            // Where Linux uses huge pages on its own, 1 byte would take 2 MiB.
            // SAFETY: it changes nothing in the chunk.
            keep_errno(|| unsafe { libc::madvise(chunk.cast(), CHUNK, libc::MADV_NOHUGEPAGE) });
        }
        chunk
    }

    /// Unmaps what `map` gave out for this size and alignment. Nothing may use it any more.
    pub unsafe fn unmap(start: *mut u8, size: usize, _align: usize) {
        let (start, size) = (start.cast(), size.next_multiple_of(PAGE));
        // Linux refuses to split a mapping of a process that has the most it may have. Then the pages
        // stay mapped, but their memory goes back.
        // SAFETY: the caller's mapping is no longer in use.
        keep_errno(|| unsafe {
            if stuck() || libc::munmap(start, size) != 0 {
                libc::madvise(start, size, libc::MADV_DONTNEED);
            }
        });
    }

    /// Resizes a mapping of `map`, which may move, or returns null and leaves it as it is.
    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        let (old, new) = (old.next_multiple_of(PAGE), new.next_multiple_of(PAGE));
        if full() || fixed() {
            return null_mut();
        }
        // SAFETY: the caller has the whole mapping, and uses only the new place from then on.
        let moved =
            keep_errno(|| unsafe { libc::mremap(start.cast(), old, new, libc::MREMAP_MAYMOVE) });
        if moved == libc::MAP_FAILED {
            return null_mut();
        }
        moved.cast()
    }

    /// Gives the memory of pages without a block back to Linux. They stay mapped and are zero from then
    /// on. False when Linux refuses, as it does for locked memory, and they are as they were.
    pub unsafe fn empty(start: *mut u8, size: usize) -> bool {
        #[cfg(test)]
        if super::LOCKED.get() {
            return false;
        }
        // SAFETY: nobody needs what is in the caller's pages.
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

    pub fn map(size: usize, align: usize) -> *mut u8 {
        if full() {
            return null_mut();
        }
        // SAFETY: the size is not 0.
        let start = unsafe { System.alloc_zeroed(layout(size, align)) };
        start.expose_provenance();
        start
    }

    pub fn map_chunk() -> *mut u8 {
        map(CHUNK, CHUNK)
    }

    /// The caller's pointer may be valid for its block alone, which ends before the mapping does.
    pub unsafe fn unmap(start: *mut u8, size: usize, align: usize) {
        let start = with_exposed_provenance_mut(start.addr());
        // SAFETY: `map` or `remap` took it from there with the same layout.
        unsafe { System.dealloc(start, layout(size, align)) }
    }

    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        if full() || fixed() {
            return null_mut();
        }
        let start = with_exposed_provenance_mut(start.addr());
        let new = new.next_multiple_of(PAGE);
        // SAFETY: as in `unmap`.
        let moved = unsafe { System.realloc(start, layout(old, PAGE), new) };
        moved.expose_provenance();
        moved
    }

    /// Refuses, since a write would be one to a block that is still being dropped.
    pub unsafe fn empty(_start: *mut u8, _size: usize) -> bool {
        false
    }
}
