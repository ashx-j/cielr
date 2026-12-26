//! cielR's heap on Linux. It holds little memory in a process that is idle most of the time, since
//! every open thread is a process of its own.
//!
//! - Blocks come from chunks of 1 MiB, cut into pages of 4 KiB. A small block shares a slab, 1 or
//!   more pages, with blocks of its class. A larger one has whole pages to itself, and one above
//!   `LARGEST_RUN` pages is a mapping of its own.
//! - What the heap knows about its blocks is at the start of their chunk. No block has a header,
//!   and the heap never reads or writes free memory.
//! - Blocks stay together. A run takes pages that hold memory before others, then those of the newest
//!   chunk, and in it the lowest that fit. A small block goes to the first slab of its class with room.
//!   About the first `MOST_PASSED` of them are in the order of their addresses, the others are not.
//! - A slab returns to its chunk with its last block. Linux gets back what no allocation needed for a
//!   while, and never on a timer. While a turn works the heap holds that instead, since the next tool
//!   call or request needs the same pages again. Linux gets it at `release`, before a mapping,
//!   or once a long answer needed none of it.
//! - The heap has parts, each with a lock and chunks of its own. All threads share the first part,
//!   since 1 thread of cielR does nearly all the work. A thread that often waits for another moves to
//!   a part of its own until that part rests. A block always goes back to the part its chunk is in.
//! - A panic would take memory while a lock is held, so the heap aborts instead.
//! - Every call leaves `errno` as it is, as the `free` of musl does. Rust frees a path before it reads
//!   why the call with it failed.

#[cfg(any(target_env = "musl", test))]
mod c;
mod system;

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::mem;
use std::process::abort;
use std::ptr::{self, null_mut};
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

use crate::limits::BLOCKING_THREADS;

const PAGE: usize = 4096;
const CHUNK: usize = 1 << 20;
const PAGES: usize = CHUNK / PAGE;
/// The most pages a run in a chunk has.
const LARGEST_RUN: usize = 64;
/// The most free pages that hold memory. Each write of a request's body takes and drops about 20
/// pages, 4 buffers of 5 for TLS. With less than that, every write would give pages back and fault
/// them in again.
const MOST_KEPT: usize = 96;
/// The kept pages that stay when there are more than `MOST_KEPT`. The others go back together, since
/// pages next to each other take 1 call.
const KEPT_LEFT: usize = 64;
/// The kept pages that stay although nothing needs them. The next turn takes them again, so with none
/// a turn of text would fault in more pages than the C library's malloc does.
const LEAST_KEPT: usize = 8;
/// The allocations and the frees between 2 checks for kept pages that nothing needs. A write of a
/// request's body takes and drops about 10 blocks, so the pages of an upload stay until it ends.
const CHECK_EVERY: usize = 64;
/// The checks between 2 looks for held pages that nothing needed since the look before. So a page goes
/// back after 1 to 2 times as many. The model's answer takes 1 check for about 60 characters. A short
/// answer and its tool call are over before that, and next to the work of a long one the page faults of
/// the next request cost little.
const HELD_CHECKS: usize = 12;
/// The first part, and 1 for each thread of tokio's pool.
const PARTS: usize = 1 + BLOCKING_THREADS;
// `Chunk::part` holds the number of a part in 1 byte.
const _: () = assert!(PARTS <= 256);
/// How often a thread waits for others before it moves. An ordinary turn stays below it, so its
/// threads share the first part and its free memory.
const MOST_WAITS: usize = if cfg!(miri) { 2 } else { 64 };
/// The most slabs one passes on its way to its place in the list of its class.
const MOST_PASSED: usize = 64;
/// Pages the head of a chunk takes.
const HEAD: usize = size_of::<Chunk>().div_ceil(PAGE);

/// Every class is a multiple of it, and so is where a block starts.
const ALIGN: usize = 16;

/// The size of a block and the pages of a slab, for each class.
#[rustfmt::skip]
const CLASSES: [(usize, usize); 26] = [
    (16, 1), (32, 1), (48, 1), (64, 1), (80, 1), (96, 1), (112, 1), (128, 1),
    (160, 1), (192, 1), (224, 1), (256, 1), (320, 1), (384, 1), (448, 1), (512, 1),
    (640, 1), (768, 1), (896, 2), (1024, 1), (1280, 1), (1536, 3), (2048, 1), (2560, 5),
    (3072, 3), (3584, 7),
];
const LARGEST_CLASS: usize = CLASSES[CLASSES.len() - 1].0;

/// The smallest class for each size, in steps of `ALIGN`.
static CLASS_OF: [u8; LARGEST_CLASS / ALIGN + 1] = {
    let mut classes = [0; LARGEST_CLASS / ALIGN + 1];
    let (mut at, mut class) = (0, 0);
    while at < classes.len() {
        if at * ALIGN > CLASSES[class].0 {
            class += 1;
        }
        classes[at] = class as u8;
        at += 1;
    }
    classes
};

/// A bit for each of up to 256 things: the pages of a chunk or the blocks of a slab.
#[derive(Clone, Copy)]
struct Bits([u64; 4]);

impl Bits {
    const EMPTY: Bits = Bits([0; 4]);

    fn first(count: usize) -> Bits {
        let mut bits = Bits::EMPTY;
        bits.set(0, count);
        bits
    }

    /// Calls `act` with each word that has some of these bits, and a mask of them.
    fn each(at: usize, count: usize, mut act: impl FnMut(usize, u64)) {
        let (mut at, end) = (at, at + count);
        while at < end {
            let (word, bit) = (at / 64, at % 64);
            let len = (64 - bit).min(end - at);
            act(word, (u64::MAX >> (64 - len)) << bit);
            at += len;
        }
    }

    fn set(&mut self, at: usize, count: usize) {
        Bits::each(at, count, |word, mask| self.0[word] |= mask);
    }

    fn clear(&mut self, at: usize, count: usize) {
        Bits::each(at, count, |word, mask| self.0[word] &= !mask);
    }

    /// How many of these are set.
    fn count(&self, at: usize, count: usize) -> usize {
        let mut set = 0;
        Bits::each(at, count, |word, mask| {
            set += (self.0[word] & mask).count_ones()
        });
        set as usize
    }

    fn is_empty(&self) -> bool {
        self.0[0] | self.0[1] | self.0[2] | self.0[3] == 0
    }

    /// Takes the lowest set bit out.
    fn take(&mut self) -> Option<usize> {
        let word = self.0.iter().position(|word| *word != 0)?;
        let bit = self.0[word].trailing_zeros() as usize;
        self.0[word] &= self.0[word] - 1;
        Some(word * 64 + bit)
    }

    /// The first run of set bits from `from` on, as its start and length.
    fn run(&self, from: usize) -> Option<(usize, usize)> {
        let find = |from: usize, flip: u64| {
            let mut word = from / 64;
            let mut bits = (*self.0.get(word)? ^ flip) & (u64::MAX << (from % 64));
            while bits == 0 {
                word += 1;
                bits = self.0.get(word)? ^ flip;
            }
            Some(word * 64 + bits.trailing_zeros() as usize)
        };
        let start = find(from, 0)?;
        Some((start, find(start, u64::MAX).unwrap_or(256) - start))
    }

    /// The first `count` set bits in a row.
    fn fit(&self, count: usize) -> Option<usize> {
        let mut from = 0;
        loop {
            let (start, len) = self.run(from)?;
            if len >= count {
                return Some(start);
            }
            from = start + len;
        }
    }
}

/// Blocks of 1 class.
struct Slab {
    free: Bits,
    /// Its neighbours in `Part::slabs`, while it has a free block.
    next: *mut Slab,
    previous: *mut Slab,
    used: usize,
}

/// The head of a chunk, at its start. Threads read `part` without the lock of the part, so a
/// reference may only cover 1 of the other fields, never the whole head.
///
/// Every block needs the fields before `slabs`, which has 14 KiB. In this order they share the first
/// page with the slabs of the first pages. The compiler would put `slabs` first, and use 1 page more.
#[repr(C)]
struct Chunk {
    next: *mut Chunk,
    free_pages: usize,
    free: Bits,
    /// Free pages that still hold memory.
    kept: Bits,
    /// For each page of a slab, the slab's first page.
    slab_of: [u8; PAGES],
    /// The part of the heap it belongs to, as long as it exists.
    part: u8,
    /// For each first page of a slab.
    slabs: [Slab; PAGES],
}

/// A part of the heap.
struct Part {
    number: usize,
    chunks: *mut Chunk,
    /// Free pages that still hold memory, in all chunks.
    kept: usize,
    /// Chunks without a block.
    empty: usize,
    /// How many of the kept pages the heap holds, and would have given back otherwise.
    owed: usize,
    /// The least that `owed` was since the last look for held pages that nothing needed.
    least_owed: usize,
    /// The checks since then.
    held_checks: usize,
    /// The least that `kept` was since the last check, without what it owes.
    unneeded: usize,
    /// How many of the kept pages nothing needed between the 2 checks before.
    unneeded_before: usize,
    /// All there were, and how many of them at the last check and the last look.
    allocations: usize,
    checked: usize,
    looked: usize,
    /// Since the last check.
    frees: usize,
    /// Whether Linux refused to take pages back, as it does for locked memory. It is not asked again.
    locked: bool,
    /// Whether a look found it unused. Its threads go back to the first part.
    rests: bool,
    /// For each class, its slabs with a free block, in the order `list` gives them.
    slabs: [*mut Slab; CLASSES.len()],
}

pub struct Heap {
    parts: [Mutex<Part>; PARTS],
    /// How many more `hold`s than `release`s there were.
    holds: AtomicIsize,
}

thread_local! {
    /// The part this thread takes blocks from.
    static PART: Cell<usize> = const { Cell::new(0) };
    /// How often it waited there.
    static WAITS: Cell<usize> = const { Cell::new(0) };
}
/// Threads that moved to another part.
static MOVED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: the pointers lead to chunks, which no thread owns.
unsafe impl Send for Part {}

/// Takes `by` from a count, which was wrong before when it is too small for that. The panic of a debug
/// build would hang, since its message takes the lock. The release build checks no `-=`, so not this one.
fn lower(count: &mut usize, by: usize) {
    if cfg!(debug_assertions) && *count < by {
        abort();
    }
    *count -= by;
}

/// The chunk of a block, and the block's offset in it.
fn chunk_of(block: *mut u8) -> (*mut Chunk, usize) {
    let offset = block.addr() % CHUNK;
    // The block's own pointer may only reach the block.
    (
        ptr::with_exposed_provenance_mut(block.addr() - offset),
        offset,
    )
}

/// The class of a block, or `None` when it is too large for a slab.
fn class_of(size: usize, align: usize) -> Option<usize> {
    let class = usize::from(*CLASS_OF.get(size.div_ceil(ALIGN))?);
    if align <= ALIGN {
        return Some(class);
    }
    (class..CLASSES.len()).find(|class| CLASSES[*class].0.is_multiple_of(align))
}

/// Where a block of some size and alignment is.
enum Place {
    /// In a slab of this class.
    Slab(usize),
    /// In so many pages of a chunk.
    Run(usize),
    /// In a mapping of its own.
    Mapping,
}

fn place_of(size: usize, align: usize) -> Place {
    if let Some(class) = class_of(size, align) {
        return Place::Slab(class);
    }
    // Rust allows a size of 0 for no block, but a run without a page would break the counts.
    match size.div_ceil(PAGE).max(1) {
        pages if pages <= LARGEST_RUN && align <= PAGE => Place::Run(pages),
        _ => Place::Mapping,
    }
}

impl Heap {
    pub const fn new() -> Heap {
        let mut parts = [const { Mutex::new(Part::new(0)) }; PARTS];
        let mut number = 1;
        while number < PARTS {
            parts[number] = Mutex::new(Part::new(number));
            number += 1;
        }
        Heap {
            parts,
            holds: AtomicIsize::new(0),
        }
    }

    /// Keeps pages that nothing needs from Linux, while there were more `hold`s than `release`s.
    pub fn hold(&self) {
        self.holds.fetch_add(1, Relaxed);
    }

    /// Gives back what the heap held. It may come before its `hold`, for a while without one.
    pub fn release(&self) {
        if self.holds.fetch_sub(1, Relaxed) > 0 {
            self.give_owed();
        }
    }

    fn give_owed(&self) {
        let parts = if MOVED.load(Relaxed) > 0 { PARTS } else { 1 };
        for number in 0..parts {
            self.lock(number).give_owed();
        }
    }

    /// Gives back what the heap holds before it takes a mapping, which has no use for those pages. They
    /// would lie next to it at the peak of the process.
    #[inline(never)]
    fn before_mapping(&self) {
        if self.holds.load(Relaxed) > 0 {
            self.give_owed();
        }
    }

    #[cfg(test)]
    pub fn holds(&self) -> isize {
        self.holds.load(Relaxed)
    }

    /// A part, unless another thread has it.
    fn try_lock(&self, number: usize) -> Option<MutexGuard<'_, Part>> {
        match self.parts[number].try_lock() {
            Ok(part) => Some(part),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn lock(&self, number: usize) -> MutexGuard<'_, Part> {
        self.try_lock(number).unwrap_or_else(|| self.wait(number))
    }

    /// std's lock takes no memory on Linux, as of Rust 1.100.
    #[cold]
    #[inline(never)]
    fn wait(&self, number: usize) -> MutexGuard<'_, Part> {
        system::keep_errno(|| {
            self.parts[number]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// The part this thread takes blocks from.
    fn own(&self) -> MutexGuard<'_, Part> {
        let number = PART.get();
        let part = (self.try_lock(number)).unwrap_or_else(|| self.wait_or_move(number));
        if part.rests {
            drop(part);
            PART.set(0);
            return self.lock(0);
        }
        part
    }

    /// The main thread never moves. It runs the runtime, and its blocks live long.
    #[cold]
    #[inline(never)]
    fn wait_or_move(&self, number: usize) -> MutexGuard<'_, Part> {
        WAITS.set(WAITS.get() + 1);
        if WAITS.get() < MOST_WAITS {
            return self.wait(number);
        }
        WAITS.set(0);
        if system::in_main_thread() {
            return self.wait(number);
        }
        PART.set(1 + MOVED.fetch_add(1, Relaxed) % (PARTS - 1));
        let mut part = self.lock(PART.get());
        part.rests = false;
        part
    }

    /// Looks at the parts for which a thread moved.
    #[cold]
    #[inline(never)]
    fn look(&self) {
        for mut part in (1..PARTS).filter_map(|number| self.try_lock(number)) {
            part.look();
        }
    }
}

impl Part {
    const fn new(number: usize) -> Part {
        Part {
            number,
            chunks: null_mut(),
            kept: 0,
            empty: 0,
            owed: 0,
            least_owed: 0,
            held_checks: 0,
            unneeded: 0,
            unneeded_before: 0,
            allocations: 0,
            checked: 0,
            looked: 0,
            frees: 0,
            locked: false,
            rests: false,
            slabs: [null_mut(); CLASSES.len()],
        }
    }

    /// Takes a block of a class, or returns null when Linux has no memory.
    fn block(&mut self, class: usize) -> *mut u8 {
        self.allocations += 1;
        let (size, pages) = CLASSES[class];
        let mut slab = self.slabs[class];
        if slab.is_null() {
            let (start, _) = self.pages(pages);
            if start.is_null() {
                return start;
            }
            let (chunk, offset) = chunk_of(start);
            let first = offset / PAGE;
            // SAFETY: `pages` took these pages for this slab, and their chunk is mapped.
            unsafe {
                (&mut (*chunk).slab_of)[first..first + pages].fill(first as u8);
                slab = &raw mut (*chunk).slabs[first];
                slab.write(Slab {
                    free: Bits::first(pages * PAGE / size),
                    next: null_mut(),
                    previous: null_mut(),
                    used: 0,
                });
            }
            self.slabs[class] = slab;
        }
        // SAFETY: a listed slab has a block, so its chunk is mapped, and only this part uses its head.
        unsafe {
            let Some(at) = (*slab).free.take() else {
                abort()
            };
            (*slab).used += 1;
            if (*slab).free.is_empty() {
                self.unlist(class, slab);
            }
            let (chunk, _) = chunk_of(slab.cast());
            let first = slab.offset_from_unsigned((&raw const (*chunk).slabs).cast());
            chunk.cast::<u8>().add(first * PAGE + at * size)
        }
    }

    /// Takes back a block. It has to be in a chunk of this part.
    unsafe fn free_block(&mut self, block: *mut u8, class: usize) {
        let (size, pages) = CLASSES[class];
        let (chunk, offset) = chunk_of(block);
        // SAFETY: the caller's block keeps its chunk mapped, and only this part uses the chunk's head.
        unsafe {
            let first = usize::from((*chunk).slab_of[offset / PAGE]);
            let slab = &raw mut (*chunk).slabs[first];
            let was_full = (*slab).free.is_empty();
            let at = (offset - first * PAGE) / size;
            // A wrong layout or a second free. A panic would hang, since its message takes the lock.
            if at >= pages * PAGE / size || (*slab).used == 0 || (*slab).free.count(at, 1) != 0 {
                abort();
            }
            (*slab).free.set(at, 1);
            lower(&mut (*slab).used, 1);
            if (*slab).used == 0 {
                if !was_full {
                    self.unlist(class, slab);
                }
                self.free_pages(chunk, first, pages);
            } else if was_full {
                self.list(class, slab);
            }
        }
    }

    /// Puts a slab in its class's list, by address among the first `MOST_PASSED`. It has to be one of
    /// this part, and not in the list.
    unsafe fn list(&mut self, class: usize, slab: *mut Slab) {
        let (mut previous, mut next) = (null_mut::<Slab>(), self.slabs[class]);
        // SAFETY: the caller's slab and those in the list are in mapped chunks of this part.
        unsafe {
            let mut passed = 0;
            while !next.is_null() && next < slab && passed < MOST_PASSED {
                (previous, next) = (next, (*next).next);
                passed += 1;
            }
            (*slab).previous = previous;
            (*slab).next = next;
            if !next.is_null() {
                (*next).previous = slab;
            }
            if previous.is_null() {
                self.slabs[class] = slab;
            } else {
                (*previous).next = slab;
            }
        }
    }

    /// Takes a slab out of its class's list, in which it has to be.
    unsafe fn unlist(&mut self, class: usize, slab: *mut Slab) {
        // SAFETY: the caller's slab and its neighbours in the list are in mapped chunks of this part.
        unsafe {
            let Slab { next, previous, .. } = *slab;
            if !next.is_null() {
                (*next).previous = previous;
            }
            if previous.is_null() {
                self.slabs[class] = next;
            } else {
                (*previous).next = next;
            }
        }
    }

    /// Takes `count` pages in a row, kept ones first, and says whether they are all zero. The pointer
    /// is null when Linux has no memory.
    fn pages(&mut self, count: usize) -> (*mut u8, bool) {
        self.allocations += 1;
        // SAFETY: the chunks in the list are mapped, only this part uses their heads, and a new chunk
        // is all zero, which is a valid head.
        unsafe {
            let mut found = None;
            let mut chunk = self.chunks;
            // The kept pages from `chunk` on. With too few of them, the first place serves.
            let mut kept = self.kept;
            while !chunk.is_null() && (found.is_none() || kept >= count) {
                lower(&mut kept, (*chunk).kept.count(0, PAGES));
                if (*chunk).free_pages >= count {
                    if let Some(first) = (*chunk).kept.fit(count) {
                        found = Some((chunk, first));
                        break;
                    }
                    if found.is_none() {
                        found = (*chunk).free.fit(count).map(|first| (chunk, first));
                    }
                }
                chunk = (*chunk).next;
            }
            let (chunk, first) = match found {
                Some(found) => found,
                None => {
                    let chunk = system::map_chunk().cast::<Chunk>();
                    if chunk.is_null() {
                        return (null_mut(), false);
                    }
                    chunk.expose_provenance();
                    (*chunk).part = self.number as u8;
                    (*chunk).next = self.chunks;
                    (*chunk).free_pages = PAGES - HEAD;
                    (*chunk).free.set(HEAD, PAGES - HEAD);
                    self.chunks = chunk;
                    self.empty += 1;
                    (chunk, HEAD)
                }
            };
            let kept = self.take_pages(chunk, first, count);
            (chunk.cast::<u8>().add(first * PAGE), kept == 0)
        }
    }

    /// Takes these pages, and says how many of them were kept. They have to be free ones of this part.
    unsafe fn take_pages(&mut self, chunk: *mut Chunk, first: usize, count: usize) -> usize {
        // SAFETY: the caller's chunk is mapped, and only this part uses its head.
        let kept = unsafe {
            lower(
                &mut self.empty,
                usize::from((*chunk).free_pages == PAGES - HEAD),
            );
            (*chunk).free.clear(first, count);
            lower(&mut (*chunk).free_pages, count);
            let kept = (*chunk).kept.count(first, count);
            (*chunk).kept.clear(first, count);
            kept
        };
        lower(&mut self.kept, kept);
        self.owed = self.owed.min(self.kept);
        self.least_owed = self.least_owed.min(self.owed);
        self.unneeded = self.unneeded.min(self.kept - self.owed);
        kept
    }

    /// Takes back pages of a block or a slab. They have to be in a chunk of this part.
    unsafe fn free_pages(&mut self, chunk: *mut Chunk, first: usize, count: usize) {
        // SAFETY: the caller's pages keep the chunk mapped, and only this part uses its head.
        unsafe {
            if first + count > PAGES || (*chunk).free.count(first, count) != 0 {
                abort();
            }
            (*chunk).free.set(first, count);
            (*chunk).kept.set(first, count);
            (*chunk).free_pages += count;
            self.empty += usize::from((*chunk).free_pages == PAGES - HEAD);
        }
        self.kept += count;
        // Of locked memory only empty chunks go back.
        if self.kept > MOST_KEPT && (!self.locked || self.empty > 1) {
            let mut count = self.kept - KEPT_LEFT;
            // Without a hold there were fewer, and none of those would go back here.
            if self.kept - self.owed <= MOST_KEPT {
                count = count.min(self.owed);
            }
            self.give_back(count, 1);
        }
    }

    /// Notes that a block was freed, and gives back the kept pages that nothing needed since the
    /// check before the last one, except for `LEAST_KEPT`. While the heap holds them, it only counts
    /// them as owed, until nothing needed them for `HELD_CHECKS`. A run of only frees or only
    /// allocations says nothing about what is needed. True when it is time to look at the other parts.
    fn count_free(&mut self, holds: &AtomicIsize) -> bool {
        self.frees += 1;
        if self.frees < CHECK_EVERY || self.allocations - self.checked < CHECK_EVERY {
            return false;
        }
        let count = self.unneeded.min(self.unneeded_before);
        self.unneeded_before = self.unneeded - count;
        self.owed += count.min((self.kept - self.owed).saturating_sub(LEAST_KEPT));
        self.held_checks += 1;
        if holds.load(Relaxed) <= 0 {
            self.give_owed();
        } else if self.held_checks >= HELD_CHECKS {
            if self.least_owed > 0 {
                self.give_back(self.least_owed, 1);
            }
            self.least_owed = self.owed;
            self.held_checks = 0;
        }
        self.unneeded = self.kept - self.owed;
        self.checked = self.allocations;
        self.frees = 0;
        self.number == 0
    }

    fn give_owed(&mut self) {
        let owed = mem::take(&mut self.owed);
        self.least_owed = 0;
        if owed > 0 {
            self.give_back(owed, 1);
        }
    }

    /// Lets the part rest, and gives all its free memory back, when no thread took a block since the
    /// last look.
    fn look(&mut self) {
        self.rests = self.looked == self.allocations;
        self.looked = self.allocations;
        if self.rests && !self.chunks.is_null() {
            self.give_back(self.kept, 0);
        }
    }

    /// Gives the memory of `count` kept pages back to Linux, those `pages` would take last, and all
    /// empty chunks but the first `spare`.
    fn give_back(&mut self, count: usize, spare: usize) {
        let before = self.kept;
        let mut stay = self.kept - count;
        // The kept pages from `link` on, and the empty chunks before it.
        let (mut kept, mut passed) = (self.kept, 0);
        let mut link = &raw mut self.chunks;
        // SAFETY: the chunks in the list are mapped and only this part uses their heads. An empty one has
        // no block, and no block is in a kept page.
        unsafe {
            while !(*link).is_null() && (kept > 0 && !self.locked || self.empty > spare) {
                let chunk = *link;
                let here = (*chunk).kept.count(0, PAGES);
                lower(&mut kept, here);
                if (*chunk).free_pages == PAGES - HEAD {
                    if passed == spare {
                        lower(&mut self.kept, here);
                        lower(&mut self.empty, 1);
                        *link = (*chunk).next;
                        system::unmap(chunk.cast(), CHUNK, CHUNK);
                        continue;
                    }
                    passed += 1;
                }
                let mut from = 0;
                while !self.locked
                    && let Some((start, len)) = (*chunk).kept.run(from)
                {
                    from = start + len;
                    let first = start + stay.min(len);
                    stay -= first - start;
                    let gone = from - first;
                    if gone > 0 {
                        let start = chunk.cast::<u8>().add(first * PAGE);
                        self.locked = !system::empty(start, gone * PAGE);
                        if !self.locked {
                            (*chunk).kept.clear(first, gone);
                            lower(&mut self.kept, gone);
                        }
                    }
                }
                link = &raw mut (*chunk).next;
            }
        }
        self.owed = self.owed.saturating_sub(before - self.kept);
        self.least_owed = self.least_owed.min(self.owed);
        self.unneeded = self.unneeded.min(self.kept - self.owed);
    }
}

// The calls are all over the program, so what they pass counts. Nearly every block has at most
// `ALIGN`, which the `_usual` functions leave out, and only 1 copy of each function is in memory.
impl Heap {
    #[inline(never)]
    fn alloc_usual(&self, size: usize) -> *mut u8 {
        self.take(size, ALIGN)
    }

    #[inline(never)]
    fn alloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        self.take(size, align)
    }

    /// `give` for a block with at most `ALIGN`.
    #[inline(never)]
    unsafe fn dealloc_usual(&self, block: *mut u8, size: usize) {
        // SAFETY: the caller keeps what `give` asks for.
        unsafe { self.give(block, size, ALIGN) }
    }

    /// `give` for the others.
    #[inline(never)]
    unsafe fn dealloc_aligned(&self, block: *mut u8, size: usize, align: usize) {
        // SAFETY: the caller keeps what `give` asks for.
        unsafe { self.give(block, size, align) }
    }

    fn take(&self, size: usize, align: usize) -> *mut u8 {
        match place_of(size, align) {
            Place::Slab(class) => self.own().block(class),
            Place::Run(pages) => self.own().pages(pages).0,
            Place::Mapping => {
                self.before_mapping();
                system::map(size, align)
            }
        }
    }

    /// Takes back a block. It has to be one of this heap, with this size and alignment.
    unsafe fn give(&self, block: *mut u8, size: usize, align: usize) {
        let (chunk, offset) = chunk_of(block);
        // SAFETY: the caller's block is where its size and alignment say, and keeps its chunk mapped.
        // The chunk names its part, for as long as it exists.
        let look = unsafe {
            let lock = || self.lock((*chunk).part.into());
            match place_of(size, align) {
                Place::Slab(class) => {
                    let mut part = lock();
                    part.free_block(block, class);
                    part.count_free(&self.holds)
                }
                Place::Run(pages) => {
                    let mut part = lock();
                    part.free_pages(chunk, offset / PAGE, pages);
                    part.count_free(&self.holds)
                }
                Place::Mapping => return system::unmap(block, size, align),
            }
        };
        if look && MOVED.load(Relaxed) > 0 {
            self.look();
        }
    }

    /// Gives a block another number of pages where it is, if it can. It has to be a run of `old`.
    unsafe fn resize(&self, block: *mut u8, old: usize, new: usize) -> bool {
        if new == old {
            return true;
        }
        let (chunk, offset) = chunk_of(block);
        let end = offset / PAGE + old;
        // SAFETY: the caller's block keeps its chunk mapped and has the pages before `end`. Those after
        // it are only taken when they are free, under the lock of the chunk's part.
        unsafe {
            let mut part = self.lock((*chunk).part.into());
            if new < old {
                part.free_pages(chunk, end - (old - new), old - new);
                return true;
            }
            let more = new - old;
            let fits = end + more <= PAGES && (*chunk).free.count(end, more) == more;
            if fits {
                part.take_pages(chunk, end, more);
            }
            fits
        }
    }
}

// SAFETY: a block's size and alignment alone say whether it is in a slab, has pages, or is a mapping,
// so `dealloc` and `realloc` find it where `alloc` made it. `Part` marks what is taken, and hands out
// nothing twice.
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match layout.align() {
            ..=ALIGN => self.alloc_usual(layout.size()),
            align => self.alloc_aligned(layout.size(), align),
        }
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: the caller's block is one of this heap with this layout.
        unsafe {
            match layout.align() {
                ..=ALIGN => self.dealloc_usual(block, layout.size()),
                align => self.dealloc_aligned(block, layout.size(), align),
            }
        }
    }

    #[inline(never)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        let (block, zero) = match place_of(size, align) {
            Place::Slab(class) => (self.own().block(class), false),
            Place::Run(pages) => self.own().pages(pages),
            Place::Mapping => {
                self.before_mapping();
                (system::map(size, align), true)
            }
        };
        if !zero && !block.is_null() {
            // SAFETY: the block is new and has at least `size` bytes.
            unsafe { block.write_bytes(0, size) };
        }
        block
    }

    #[inline(never)]
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        // SAFETY: the caller's block is one of this heap with this layout, and `moved` is another one.
        unsafe {
            let stays = match (place_of(size, align), place_of(new_size, align)) {
                (Place::Slab(old), Place::Slab(new)) => old == new,
                (Place::Run(old), Place::Run(new)) => self.resize(block, old, new),
                (Place::Mapping, Place::Mapping) if align <= PAGE => {
                    if new_size > size {
                        self.before_mapping();
                    }
                    let moved = system::remap(block, size, new_size);
                    if !moved.is_null() {
                        return moved;
                    }
                    false
                }
                _ => false,
            };
            if stays {
                // The caller's pointer may only be valid for the old size.
                return ptr::with_exposed_provenance_mut(block.addr());
            }
            let moved = self.take(new_size, align);
            if !moved.is_null() {
                ptr::copy_nonoverlapping(block, moved, size.min(new_size));
                self.give(block, size, align);
            }
            moved
        }
    }
}

#[cfg(test)]
mod tests;
