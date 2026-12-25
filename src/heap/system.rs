//! The memory calls of the heap. Miri knows few of them, so there the system's allocator stands in.

pub use calls::{empty, fill, map, map_chunk, remap, unmap};

#[cfg(test)]
thread_local! {
    /// Whether Linux has no memory left for this thread.
    pub static FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn full() -> bool {
    #[cfg(test)]
    return FULL.get();
    #[cfg(not(test))]
    false
}

#[cfg(not(miri))]
mod calls {
    use std::ptr::null_mut;

    use super::super::{CHUNK, PAGE};
    use super::full;

    /// Maps zeroed memory at a multiple of `align`, or returns null.
    pub unsafe fn map(size: usize, align: usize) -> *mut u8 {
        let size = size.next_multiple_of(PAGE);
        // Linux gives every multiple of `PAGE`. For a larger one, what is too much goes back.
        let extra = if align > PAGE { align } else { 0 };
        if full() {
            return null_mut();
        }
        unsafe {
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
            let start = start.cast::<u8>();
            let before = start.addr().next_multiple_of(align) - start.addr();
            if before > 0 {
                libc::munmap(start.cast(), before);
            }
            if extra > before {
                libc::munmap(start.add(before + size).cast(), extra - before);
            }
            start.add(before)
        }
    }

    /// Maps a zeroed chunk, or returns null.
    pub unsafe fn map_chunk() -> *mut u8 {
        unsafe {
            let chunk = map(CHUNK, CHUNK);
            if !chunk.is_null() {
                // Where Linux uses huge pages on its own, 1 byte would take 2 MiB.
                libc::madvise(chunk.cast(), CHUNK, libc::MADV_NOHUGEPAGE);
            }
            chunk
        }
    }

    pub unsafe fn unmap(start: *mut u8, size: usize, _align: usize) {
        unsafe { libc::munmap(start.cast(), size.next_multiple_of(PAGE)) };
    }

    /// Resizes a mapping that may move, or returns null and leaves it as it is.
    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        let (old, new) = (old.next_multiple_of(PAGE), new.next_multiple_of(PAGE));
        if full() {
            return null_mut();
        }
        let moved = unsafe { libc::mremap(start.cast(), old, new, libc::MREMAP_MAYMOVE) };
        if moved == libc::MAP_FAILED {
            return null_mut();
        }
        moved.cast()
    }

    /// Gives memory to pages, and says whether they have it. Linux can do so since 5.14.
    pub unsafe fn fill(start: *mut u8, size: usize) -> bool {
        unsafe { libc::madvise(start.cast(), size, libc::MADV_POPULATE_WRITE) == 0 }
    }

    /// Gives the memory of pages back to Linux. They stay mapped, and are zero from then on.
    pub unsafe fn empty(start: *mut u8, size: usize) {
        unsafe {
            // Linux refuses for locked memory.
            if libc::madvise(start.cast(), size, libc::MADV_DONTNEED) != 0 {
                start.write_bytes(0, size);
            }
        }
    }
}

#[cfg(miri)]
mod calls {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ptr::null_mut;

    use super::super::{CHUNK, PAGE};
    use super::full;

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size.next_multiple_of(PAGE), align.max(PAGE)).unwrap()
    }

    pub unsafe fn map(size: usize, align: usize) -> *mut u8 {
        if full() {
            return null_mut();
        }
        unsafe { System.alloc_zeroed(layout(size, align)) }
    }

    pub unsafe fn map_chunk() -> *mut u8 {
        unsafe { map(CHUNK, CHUNK) }
    }

    pub unsafe fn unmap(start: *mut u8, size: usize, align: usize) {
        unsafe { System.dealloc(start, layout(size, align)) }
    }

    pub unsafe fn remap(start: *mut u8, old: usize, new: usize) -> *mut u8 {
        if full() {
            return null_mut();
        }
        unsafe { System.realloc(start, layout(old, PAGE), new.next_multiple_of(PAGE)) }
    }

    pub unsafe fn fill(_start: *mut u8, _size: usize) -> bool {
        false
    }

    pub unsafe fn empty(start: *mut u8, size: usize) {
        unsafe { start.write_bytes(0, size) }
    }
}
