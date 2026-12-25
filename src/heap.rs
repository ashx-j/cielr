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
//!   while, and never on a timer.
//! - The heap has parts, each with a lock and chunks of its own. All threads share the first part,
//!   since 1 thread of cielR does nearly all the work. A thread that often waits for another moves to
//!   a part of its own until that part rests. A block always goes back to the part its chunk is in.
//! - A panic would take memory while a lock is held, so the heap aborts instead.
//! - Every call leaves `errno` as it is, as the `free` of musl does. Rust frees a path before it reads
//!   why the call with it failed.

mod system;

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::process::abort;
use std::ptr::{self, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

const PAGE: usize = 4096;
const CHUNK: usize = 1 << 20;
const PAGES: usize = CHUNK / PAGE;
/// The most pages a run in a chunk has.
const LARGEST_RUN: usize = 64;
/// The most free pages that hold memory. Each piece of a request takes and drops about 52 pages: 2
/// buffers of 16 for the body, and 4 of 5 for TLS. With less than that, every piece would give pages
/// back and fault them in again.
const MOST_KEPT: usize = 96;
/// The kept pages that stay when there are more than `MOST_KEPT`. The others go back together, since
/// pages next to each other take 1 call.
const KEPT_LEFT: usize = 64;
/// The kept pages that stay although nothing needs them. The next turn takes them again, so with none
/// a turn of text would fault in more pages than the C library's malloc does.
const LEAST_KEPT: usize = 8;
/// The allocations and the frees between 2 checks for kept pages that nothing needs. A piece of a
/// request takes and drops about 17 blocks, so the pages of an upload stay until it ends.
const CHECK_EVERY: usize = 64;
/// The first part, and 1 for each thread of tokio's pool (`limits::BLOCKING_THREADS`).
const PARTS: usize = 5;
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
        self.0 == [0; 4]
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
    /// Its neighbours in `State::slabs`, while it has a free block.
    next: *mut Slab,
    previous: *mut Slab,
    used: usize,
}

/// The head of a chunk, at its start.
struct Chunk {
    next: *mut Chunk,
    free_pages: usize,
    free: Bits,
    /// Free pages that still hold memory.
    kept: Bits,
    /// For each page of a slab, the slab's first page.
    slab_of: [u8; PAGES],
    /// For each first page of a slab.
    slabs: [Slab; PAGES],
    /// The part of the heap it belongs to, as long as it exists.
    part: u8,
}

/// A part of the heap.
struct State {
    part: usize,
    chunks: *mut Chunk,
    /// Free pages that still hold memory, in all chunks.
    kept: usize,
    /// The least that `kept` was since the last check.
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

pub struct Heap([Mutex<State>; PARTS]);

thread_local! {
    /// The part this thread takes blocks from.
    static PART: Cell<usize> = const { Cell::new(0) };
    /// How often it waited there.
    static WAITS: Cell<usize> = const { Cell::new(0) };
}
/// Threads that moved to another part.
static MOVED: AtomicUsize = AtomicUsize::new(0);
/// `PART`'s address in the thread that took the first chunk. It is the one of the runtime, whose
/// blocks live long, and never moves.
static FIRST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: the pointers lead to chunks, which no thread owns.
unsafe impl Send for State {}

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

/// The pages of a block that is not in a slab, or `None` when it is a mapping of its own.
fn run_of(size: usize, align: usize) -> Option<usize> {
    let pages = size.div_ceil(PAGE);
    (pages <= LARGEST_RUN && align <= PAGE).then_some(pages)
}

impl Heap {
    pub const fn new() -> Heap {
        let mut parts = [const { Mutex::new(State::new(0)) }; PARTS];
        let mut part = 1;
        while part < PARTS {
            parts[part] = Mutex::new(State::new(part));
            part += 1;
        }
        Heap(parts)
    }

    fn lock(&self, part: usize) -> MutexGuard<'_, State> {
        match self.0[part].try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => self.wait(part),
        }
    }

    /// std's lock takes no memory on Linux, as of Rust 1.99.
    #[cold]
    #[inline(never)]
    fn wait(&self, part: usize) -> MutexGuard<'_, State> {
        system::keep_errno(|| self.0[part].lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The part this thread takes blocks from.
    fn own(&self) -> MutexGuard<'_, State> {
        let part = PART.get();
        let state = match self.0[part].try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => self.wait_or_move(part),
        };
        if state.rests {
            drop(state);
            PART.set(0);
            return self.lock(0);
        }
        state
    }

    #[cold]
    #[inline(never)]
    fn wait_or_move(&self, part: usize) -> MutexGuard<'_, State> {
        WAITS.set(WAITS.get() + 1);
        if WAITS.get() < MOST_WAITS || FIRST.load(Relaxed) == here() {
            return self.wait(part);
        }
        WAITS.set(0);
        PART.set(1 + MOVED.fetch_add(1, Relaxed) % (PARTS - 1));
        let mut state = self.lock(PART.get());
        state.rests = false;
        state
    }

    /// Looks at the parts for which a thread moved.
    #[cold]
    #[inline(never)]
    unsafe fn look(&self) {
        for part in &self.0[1..] {
            if let Ok(mut state) = part.try_lock() {
                unsafe { state.look() };
            }
        }
    }
}

/// What tells this thread from the others.
fn here() -> usize {
    PART.with(|part| ptr::from_ref(part).addr())
}

impl State {
    const fn new(part: usize) -> State {
        State {
            part,
            chunks: null_mut(),
            kept: 0,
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
    unsafe fn block(&mut self, class: usize) -> *mut u8 {
        self.allocations += 1;
        let (size, pages) = CLASSES[class];
        unsafe {
            let mut slab = self.slabs[class];
            if slab.is_null() {
                let (start, _) = self.pages(pages);
                if start.is_null() {
                    return start;
                }
                let (chunk, offset) = chunk_of(start);
                let first = offset / PAGE;
                (&mut (*chunk).slab_of)[first..first + pages].fill(first as u8);
                slab = &raw mut (*chunk).slabs[first];
                slab.write(Slab {
                    free: Bits::first(pages * PAGE / size),
                    next: null_mut(),
                    previous: null_mut(),
                    used: 0,
                });
                self.slabs[class] = slab;
            }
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

    unsafe fn free_block(&mut self, block: *mut u8, class: usize) {
        let (size, pages) = CLASSES[class];
        unsafe {
            let (chunk, offset) = chunk_of(block);
            let first = usize::from((*chunk).slab_of[offset / PAGE]);
            let slab = &raw mut (*chunk).slabs[first];
            let was_full = (*slab).free.is_empty();
            let at = (offset - first * PAGE) / size;
            // A wrong layout or a second free. A panic would hang, since its message takes the lock.
            if at >= pages * PAGE / size || (*slab).used == 0 || (*slab).free.count(at, 1) != 0 {
                abort();
            }
            (*slab).free.set(at, 1);
            (*slab).used -= 1;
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

    /// Puts a slab in its class's list, by address among the first `MOST_PASSED`.
    unsafe fn list(&mut self, class: usize, slab: *mut Slab) {
        unsafe {
            let (mut previous, mut next) = (null_mut::<Slab>(), self.slabs[class]);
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

    unsafe fn unlist(&mut self, class: usize, slab: *mut Slab) {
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
    unsafe fn pages(&mut self, count: usize) -> (*mut u8, bool) {
        self.allocations += 1;
        unsafe {
            let mut found = None;
            let mut chunk = self.chunks;
            while !chunk.is_null() {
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
                    if self.part == 0 && self.chunks.is_null() {
                        let _ = FIRST.compare_exchange(0, here(), Relaxed, Relaxed);
                    }
                    (*chunk).part = self.part as u8;
                    (*chunk).next = self.chunks;
                    (*chunk).free_pages = PAGES - HEAD;
                    (*chunk).free.set(HEAD, PAGES - HEAD);
                    self.chunks = chunk;
                    (chunk, HEAD)
                }
            };
            let kept = self.take_pages(chunk, first, count);
            (chunk.cast::<u8>().add(first * PAGE), kept == 0)
        }
    }

    /// Takes these free pages, and says how many of them were kept.
    unsafe fn take_pages(&mut self, chunk: *mut Chunk, first: usize, count: usize) -> usize {
        unsafe {
            let kept = (*chunk).kept.count(first, count);
            (*chunk).free.clear(first, count);
            (*chunk).kept.clear(first, count);
            (*chunk).free_pages -= count;
            self.kept -= kept;
            self.unneeded = self.unneeded.min(self.kept);
            kept
        }
    }

    /// Takes back pages of a block or a slab.
    unsafe fn free_pages(&mut self, chunk: *mut Chunk, first: usize, count: usize) {
        unsafe {
            if first + count > PAGES || (*chunk).free.count(first, count) != 0 {
                abort();
            }
            (*chunk).free.set(first, count);
            (*chunk).kept.set(first, count);
            (*chunk).free_pages += count;
            self.kept += count;
            // Of locked memory only an empty chunk goes back.
            if self.kept > MOST_KEPT && (!self.locked || (*chunk).free_pages == PAGES - HEAD) {
                self.give_back(self.kept - KEPT_LEFT, true);
            }
        }
    }

    /// Notes that a block was freed, and gives back the kept pages that nothing needed since the
    /// check before the last one, except for `LEAST_KEPT`. A run of only frees or only allocations
    /// says nothing about what is needed. True when it is time to look at the other parts.
    unsafe fn count_free(&mut self) -> bool {
        self.frees += 1;
        if self.frees < CHECK_EVERY || self.allocations - self.checked < CHECK_EVERY {
            return false;
        }
        let count = self.unneeded.min(self.unneeded_before);
        self.unneeded_before = self.unneeded - count;
        let count = count.min(self.kept.saturating_sub(LEAST_KEPT));
        if count > 0 {
            unsafe { self.give_back(count, true) };
        }
        self.unneeded = self.kept;
        self.checked = self.allocations;
        self.frees = 0;
        self.part == 0
    }

    /// Lets the part rest, and gives all its free memory back, when no thread took a block since the
    /// last look.
    unsafe fn look(&mut self) {
        self.rests = self.looked == self.allocations;
        self.looked = self.allocations;
        if self.rests && !self.chunks.is_null() {
            unsafe { self.give_back(self.kept, false) };
        }
    }

    /// Gives the memory of `count` kept pages back to Linux, those `pages` would take last, and
    /// every empty chunk but 1, or with no `spare` every one.
    unsafe fn give_back(&mut self, count: usize, spare: bool) {
        unsafe {
            let mut stay = self.kept - count;
            let mut link = &raw mut self.chunks;
            let mut spare = !spare;
            while !(*link).is_null() {
                let chunk = *link;
                if (*chunk).free_pages == PAGES - HEAD {
                    if spare {
                        self.kept -= (*chunk).kept.count(0, PAGES);
                        *link = (*chunk).next;
                        system::unmap(chunk.cast(), CHUNK, CHUNK);
                        continue;
                    }
                    spare = true;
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
                            self.kept -= gone;
                        }
                    }
                }
                link = &raw mut (*chunk).next;
            }
            self.unneeded = self.unneeded.min(self.kept);
        }
    }
}

// The calls are all over the program, so what they pass counts. Nearly every block has at most
// `ALIGN`, which the `_usual` functions leave out, and only 1 copy of each function is in memory.
impl Heap {
    #[inline(never)]
    unsafe fn alloc_usual(&self, size: usize) -> *mut u8 {
        unsafe { self.take(size, ALIGN) }
    }

    #[inline(never)]
    unsafe fn alloc_aligned(&self, size: usize, align: usize) -> *mut u8 {
        unsafe { self.take(size, align) }
    }

    #[inline(never)]
    unsafe fn dealloc_usual(&self, block: *mut u8, size: usize) {
        unsafe { self.give(block, size, ALIGN) }
    }

    #[inline(never)]
    unsafe fn dealloc_aligned(&self, block: *mut u8, size: usize, align: usize) {
        unsafe { self.give(block, size, align) }
    }

    unsafe fn take(&self, size: usize, align: usize) -> *mut u8 {
        unsafe {
            if let Some(class) = class_of(size, align) {
                return self.own().block(class);
            }
            match run_of(size, align) {
                Some(pages) => self.own().pages(pages).0,
                None => system::map(size, align),
            }
        }
    }

    unsafe fn give(&self, block: *mut u8, size: usize, align: usize) {
        unsafe {
            let (class, run) = (class_of(size, align), run_of(size, align));
            if class.is_none() && run.is_none() {
                return system::unmap(block, size, align);
            }
            let (chunk, offset) = chunk_of(block);
            let mut state = self.lock((*chunk).part.into());
            if let Some(class) = class {
                state.free_block(block, class);
            } else if let Some(pages) = run {
                state.free_pages(chunk, offset / PAGE, pages);
            }
            let look = state.count_free();
            drop(state);
            if look && MOVED.load(Relaxed) > 0 {
                self.look();
            }
        }
    }
}

// SAFETY: a block's size and alignment alone say whether it is in a slab, has pages, or is a mapping,
// so `dealloc` and `realloc` find it where `alloc` made it. `State` marks what is taken, and hands out
// nothing twice.
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            match layout.align() {
                ..=ALIGN => self.alloc_usual(layout.size()),
                align => self.alloc_aligned(layout.size(), align),
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        unsafe {
            match layout.align() {
                ..=ALIGN => self.dealloc_usual(block, layout.size()),
                align => self.dealloc_aligned(block, layout.size(), align),
            }
        }
    }

    #[inline(never)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let (size, align) = (layout.size(), layout.align());
            let (block, zero) = match (class_of(size, align), run_of(size, align)) {
                (Some(class), _) => (self.own().block(class), false),
                (None, Some(pages)) => self.own().pages(pages),
                (None, None) => (system::map(size, align), true),
            };
            if !zero && !block.is_null() {
                block.write_bytes(0, size);
            }
            block
        }
    }

    #[inline(never)]
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let (size, align) = (layout.size(), layout.align());
            let (from, to) = (class_of(size, align), class_of(new_size, align));
            if from.is_some() && from == to {
                return ptr::with_exposed_provenance_mut(block.addr());
            }
            if from.is_none() && to.is_none() {
                match (run_of(size, align), run_of(new_size, align)) {
                    (Some(old), Some(new)) => {
                        if new == old {
                            return ptr::with_exposed_provenance_mut(block.addr());
                        }
                        let (chunk, offset) = chunk_of(block);
                        let first = offset / PAGE;
                        let mut state = self.lock((*chunk).part.into());
                        if new < old {
                            state.free_pages(chunk, first + new, old - new);
                            return ptr::with_exposed_provenance_mut(block.addr());
                        }
                        let (end, more) = (first + old, new - old);
                        if end + more <= PAGES && (*chunk).free.count(end, more) == more {
                            state.take_pages(chunk, end, more);
                            return ptr::with_exposed_provenance_mut(block.addr());
                        }
                    }
                    (None, None) if align <= PAGE => {
                        let resized = system::remap(block, size, new_size);
                        if !resized.is_null() {
                            return resized;
                        }
                    }
                    _ => {}
                }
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
