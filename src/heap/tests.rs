use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::hint::black_box;
use std::process::{Command, ExitStatus};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicIsize, AtomicPtr, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, io, slice, thread};

use super::{
    Bits, CHECK_EVERY, CHUNK, CLASSES, HEAD, HELD_CHECKS, Heap, KEPT_LEFT, LARGEST_RUN, LEAST_KEPT,
    MOST_KEPT, MOST_WAITS, MOVED, PAGE, PAGES, PART, PARTS, Part, WAITS, c, chunk_of, system,
};

const STEPS: usize = if cfg!(miri) { 400 } else { 20_000 };

/// The heap of a process never ends, the ones here do.
impl Drop for Heap {
    fn drop(&mut self) {
        for part in 0..PARTS {
            let mut chunk = self.lock(part).chunks;
            while !chunk.is_null() {
                unsafe {
                    let next = (*chunk).next;
                    system::unmap(chunk.cast(), CHUNK, CHUNK);
                    chunk = next;
                }
            }
        }
    }
}

/// A block whose bytes all hold `mark`.
struct Block {
    start: *mut u8,
    layout: Layout,
    mark: u8,
}

impl Block {
    fn new(heap: &Heap, layout: Layout, zeroed: bool, mark: u8) -> Block {
        let start = unsafe {
            match zeroed {
                true => heap.alloc_zeroed(layout),
                false => heap.alloc(layout),
            }
        };
        assert!(!start.is_null());
        assert!(start.addr().is_multiple_of(layout.align()));
        let block = Block {
            start,
            layout,
            mark,
        };
        if zeroed {
            assert!(block.bytes(layout.size()) == vec![0; layout.size()]);
        }
        block.fill();
        block
    }

    /// The first `len` bytes. Those that a larger size added have no value yet.
    fn bytes(&self, len: usize) -> &[u8] {
        unsafe { slice::from_raw_parts(self.start, len) }
    }

    fn fill(&self) {
        unsafe { self.start.write_bytes(self.mark, self.layout.size()) };
    }

    fn resize(&mut self, heap: &Heap, size: usize) {
        self.check(self.layout.size());
        let kept = self.layout.size().min(size);
        // A `Vec` that was a boxed slice passes a pointer that is valid for the slice alone.
        self.start = unsafe {
            let slice = slice::from_raw_parts_mut(self.start, self.layout.size());
            heap.realloc(slice.as_mut_ptr(), self.layout, size)
        };
        assert!(!self.start.is_null());
        assert!(self.start.addr().is_multiple_of(self.layout.align()));
        self.layout = Layout::from_size_align(size, self.layout.align()).unwrap();
        self.check(kept);
        self.fill();
    }

    fn check(&self, len: usize) {
        assert!(self.bytes(len) == vec![self.mark; len]);
    }

    fn free(self, heap: &Heap) {
        self.check(self.layout.size());
        unsafe { heap.dealloc(self.start, self.layout) };
    }
}

// SAFETY: only its owner uses the memory.
unsafe impl Send for Block {}

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % end
    }

    /// Mostly small, now and then up to 2 of the largest runs.
    fn size(&mut self) -> usize {
        let bits = [7, 7, 7, 10, 10, 13, 16, 19][self.below(8)];
        1 + self.below(1 << bits)
    }
}

/// Has the heap hold pages or release them, now and then. Either may come first.
fn hold_or_release(heap: &Heap, random: &mut Random) {
    match random.below(16) {
        0 => heap.hold(),
        1 => heap.release(),
        _ => {}
    }
}

/// Takes, resizes and frees blocks at random, and checks that each keeps its bytes.
fn churn(heap: &Heap, seed: u64) {
    let mut random = Random(seed);
    let mut blocks = Vec::new();
    for step in 0..STEPS {
        // The number of blocks goes up and down, so that slabs and chunks fill and empty.
        let grow = if (step / (STEPS / 8)).is_multiple_of(2) {
            6
        } else {
            2
        };
        match random.below(10) {
            0 if !blocks.is_empty() => {
                let at = random.below(blocks.len());
                let block: &mut Block = &mut blocks[at];
                block.resize(heap, random.size());
            }
            roll if roll <= grow || blocks.is_empty() => {
                let align = 1 << [0, 3, 3, 3, 4, 6, 7, 12, 13][random.below(9)];
                let layout = Layout::from_size_align(random.size(), align).unwrap();
                let zeroed = random.below(4) == 0;
                blocks.push(Block::new(heap, layout, zeroed, step as u8));
            }
            _ => blocks.swap_remove(random.below(blocks.len())).free(heap),
        }
        hold_or_release(heap, &mut random);
    }
    for block in blocks {
        block.free(heap);
    }
}

/// The chunks of a heap, after a check of its counts.
fn chunks(state: &Part) -> usize {
    let (mut chunks, mut kept, mut empty) = (0, 0, 0);
    let mut chunk = state.chunks;
    while !chunk.is_null() {
        let head = unsafe { &*chunk };
        assert_eq!(head.free.count(0, PAGES), head.free_pages);
        kept += head.kept.count(0, PAGES);
        empty += usize::from(head.free_pages == PAGES - HEAD);
        chunks += 1;
        chunk = head.next;
    }
    assert_eq!((kept, empty), (state.kept, state.empty));
    assert!(state.least_owed <= state.owed);
    assert!(state.unneeded + state.owed <= kept && (state.locked || kept <= MOST_KEPT));
    chunks
}

/// Checks that no block is left, and that a look at the parts gives all memory back.
fn check_empty(heap: &Heap) {
    let mut state = heap.lock(0);
    let kept = state.kept;
    state.give_back(kept, 1);
    assert_eq!(chunks(&state), 1);
    assert_eq!(unsafe { (*state.chunks).free_pages }, PAGES - HEAD);
    drop(state);
    for part in 0..PARTS {
        chunks(&heap.lock(part));
        assert!(heap.lock(part).slabs.iter().all(|slab| slab.is_null()));
    }
    heap.look();
    heap.look();
    for part in 1..PARTS {
        assert_eq!(chunks(&heap.lock(part)), 0);
    }
}

#[test]
fn threads_share_a_heap_and_leave_it_empty() {
    let heap = Heap::new();
    thread::scope(|scope| {
        for seed in 1..=4u64 {
            let heap = &heap;
            scope.spawn(move || churn(heap, seed << 32 | 0x9e37_79b9));
        }
    });
    check_empty(&heap);
}

#[test]
fn threads_free_each_others_blocks() {
    // Threads are in other parts too, so `release` has to look there.
    MOVED.fetch_add(1, Relaxed);
    let heap = Heap::new();
    let (mut senders, mut receivers): (Vec<_>, Vec<_>) = (0..4).map(|_| mpsc::channel()).unzip();
    senders.rotate_left(1);
    thread::scope(|scope| {
        for (seed, sender) in senders.into_iter().enumerate() {
            let (heap, receiver) = (&heap, receivers.remove(0));
            scope.spawn(move || {
                let mut random = Random(seed as u64 + 1);
                for step in 0..STEPS / 4 {
                    if step % 16 == 0 {
                        PART.set(seed);
                        heap.lock(seed).rests = false;
                    }
                    let layout = Layout::from_size_align(random.size(), 8).unwrap();
                    sender
                        .send(Block::new(heap, layout, false, step as u8))
                        .unwrap();
                    let mut block: Block = receiver.recv().unwrap();
                    if step % 4 == 0 {
                        block.resize(heap, random.size());
                    }
                    block.free(heap);
                    hold_or_release(heap, &mut random);
                    if step % 64 == 0 {
                        heap.look();
                    }
                }
            });
        }
    });
    check_empty(&heap);
}

#[test]
fn a_thread_that_waits_often_moves_until_it_rests() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(5 * PAGE, 8).unwrap();
    let (part, block) = thread::scope(|scope| {
        let thread = scope.spawn(|| {
            WAITS.set(0);
            for _ in 0..MOST_WAITS {
                assert_eq!(PART.get(), 0);
                drop(heap.wait_or_move(0));
            }
            (PART.get(), Block::new(&heap, layout, false, 1))
        });
        thread.join().unwrap()
    });
    assert_ne!(part, 0);
    block.free(&heap);
    // The block was taken since the last look, so its pages stay.
    heap.look();
    assert_eq!(heap.lock(part).kept, 5);
    assert_eq!(chunks(&heap.lock(part)), 1);
    heap.look();
    assert_eq!(chunks(&heap.lock(part)), 0);
    // Its thread is back with the others now, and can move there again.
    PART.set(part);
    Block::new(&heap, layout, false, 1).free(&heap);
    assert_eq!((PART.get(), chunks(&heap.lock(part))), (0, 0));
    for _ in 1..PARTS {
        WAITS.set(MOST_WAITS);
        assert!(!heap.wait_or_move(0).rests);
        let block = Block::new(&heap, layout, false, 1);
        // The check of a block takes memory from the process's own heap, which shares `PART`.
        assert_ne!(PART.get(), 0);
        block.free(&heap);
    }
}

#[cfg_attr(miri, ignore = "it starts a process")]
#[test]
fn the_main_thread_never_moves() {
    let heap = Heap::new();
    let wait = || {
        PART.set(0);
        WAITS.set(0);
        for _ in 0..2 * MOST_WAITS {
            drop(heap.wait_or_move(0));
        }
        PART.get()
    };
    assert_ne!(wait(), 0);
    // A test has a thread of its own. In a process it forks, that one is the main thread.
    let mut status = -1;
    unsafe {
        match libc::fork() {
            0 => libc::_exit(wait() as i32),
            child => assert_eq!(libc::waitpid(child, &mut status, 0), child),
        }
    }
    assert_eq!(status, 0);
}

fn errno() -> *mut i32 {
    unsafe { libc::__errno_location() }
}

#[cfg_attr(miri, ignore = "the calls of the stand-in do not fail")]
#[test]
fn calls_that_linux_refuses_leave_errno_alone() {
    unsafe {
        *errno() = libc::EACCES;
        let odd = std::ptr::without_provenance_mut(PAGE + 1);
        assert!(system::map(1 << 60, 16).is_null());
        assert!(!system::empty(odd, PAGE));
        assert!(system::remap(odd, PAGE, 2 * PAGE).is_null());
        system::unmap(odd, PAGE, PAGE);
        assert_eq!(*errno(), libc::EACCES);
        system::keep_errno(|| *errno() = libc::EAGAIN);
        assert_eq!(*errno(), libc::EACCES);
    }
}

/// Rust frees a path of more than 384 bytes between a failed call and its look at `errno`.
#[cfg_attr(miri, ignore = "Miri has no signals")]
#[test]
fn waiting_for_another_thread_leaves_errno_alone() {
    extern "C" fn nothing(_signal: i32) {}
    // Without `SA_RESTART`, a signal ends the wait with EINTR.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = nothing as extern "C" fn(i32) as usize;
        assert_eq!(libc::sigaction(libc::SIGUSR1, &action, null_mut()), 0);
    }
    let heap = Heap::new();
    let layout = Layout::from_size_align(400, 1).unwrap();
    let larger = Layout::from_size_align(900, 1).unwrap();
    let block = AtomicPtr::new(null_mut());
    let calls: [&(dyn Fn() + Sync); 3] = [
        &|| block.store(unsafe { heap.alloc(layout) }, Relaxed),
        &|| {
            block.store(
                unsafe { heap.realloc(block.load(Relaxed), layout, 900) },
                Relaxed,
            )
        },
        &|| unsafe { heap.dealloc(block.load(Relaxed), larger) },
    ];
    for call in calls {
        let (sender, receiver) = mpsc::channel();
        let first = heap.lock(0);
        thread::scope(|scope| {
            scope.spawn(move || unsafe {
                sender.send(libc::pthread_self() as usize).unwrap();
                *errno() = libc::EACCES;
                call();
                assert_eq!(*errno(), libc::EACCES);
            });
            // A number for glibc, a pointer for musl.
            let waiting = receiver.recv().unwrap() as libc::pthread_t;
            for _ in 0..50 {
                thread::sleep(Duration::from_millis(1));
                assert_eq!(unsafe { libc::pthread_kill(waiting, libc::SIGUSR1) }, 0);
            }
            drop(first);
        });
    }
}

#[test]
fn blocks_of_every_class_fill_their_slabs() {
    let heap = Heap::new();
    let mut last = 0;
    for (size, pages) in CLASSES {
        let layout = |size| Layout::from_size_align(size, 8).unwrap();
        let count = pages * PAGE / size;
        assert!(count <= 256);
        let mut blocks: Vec<Block> = (0..count)
            .map(|at| {
                Block::new(
                    &heap,
                    layout(if at == 0 { last + 1 } else { size }),
                    false,
                    at as u8,
                )
            })
            .collect();
        let middle = blocks.swap_remove(count / 2);
        let start = middle.start;
        middle.free(&heap);
        blocks.push(Block::new(&heap, layout(size), false, 0));
        assert_eq!(blocks[count - 1].start, start, "a full slab of {size}");
        let taken = PAGES - HEAD - unsafe { (*heap.lock(0).chunks).free_pages };
        assert_eq!(taken, pages, "a slab of {size}");
        for block in blocks {
            block.free(&heap);
        }
        last = size;
    }
}

#[test]
fn a_run_grows_and_shrinks_in_place() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(2 * PAGE, 8).unwrap();
    let mut block = Block::new(&heap, layout, false, 7);
    let start = block.start;
    block.resize(&heap, LARGEST_RUN * PAGE);
    assert_eq!(block.start, start);
    block.resize(&heap, 3 * PAGE);
    assert_eq!(block.start, start);
    let after = Block::new(&heap, layout, true, 8);
    assert_eq!(after.start.addr(), start.addr() + 3 * PAGE);
    block.resize(&heap, 4 * PAGE);
    assert_ne!(block.start, start);
    block.resize(&heap, 2 * CHUNK);
    block.resize(&heap, 4 * CHUNK);
    block.free(&heap);
    after.free(&heap);
    chunks(&heap.lock(0));
}

/// Takes and drops the buffers a piece of a request needs, and says how many got fresh memory.
fn piece(state: &mut Part, holds: &AtomicIsize) -> usize {
    let mut fresh = 0;
    let runs = [16, 16, 5, 5, 5, 5].map(|count| unsafe {
        let (start, zero) = state.pages(count);
        start.write(1);
        fresh += usize::from(zero);
        (start, count)
    });
    for (start, count) in runs {
        let (chunk, offset) = chunk_of(start);
        unsafe {
            state.free_pages(chunk, offset / PAGE, count);
            state.count_free(holds);
        }
    }
    fresh
}

/// Takes and drops small blocks, `count` times. Another one has to stay in their slab.
fn small_work(state: &mut Part, holds: &AtomicIsize, count: usize) {
    for _ in 0..count {
        let block = state.block(0);
        unsafe { state.free_block(block, 0) };
        state.count_free(holds);
    }
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn a_release_leaves_the_pages_that_would_have_stayed_without_a_hold() {
    #[derive(Clone, Copy)]
    enum Step {
        Take(usize),
        FreeOldest,
        SmallWork(usize),
    }
    use Step::*;
    let checks = |count| SmallWork(count * CHECK_EVERY);
    for (steps, kept) in [
        // The last pages came after the check that found the others unneeded.
        (
            [
                Take(64),
                FreeOldest,
                checks(1),
                Take(20),
                checks(2),
                FreeOldest,
            ],
            28,
        ),
        // With the held pages, they are more than `MOST_KEPT`.
        (
            [
                Take(64),
                Take(64),
                FreeOldest,
                checks(3),
                checks(0),
                FreeOldest,
            ],
            72,
        ),
    ] {
        for holds in [false, true] {
            let heap = Heap::new();
            if holds {
                heap.hold();
            }
            let mut state = heap.lock(0);
            state.block(0);
            let mut runs = VecDeque::new();
            for step in steps {
                match step {
                    Take(count) => runs.push_back((state.pages(count).0, count)),
                    FreeOldest => {
                        let (start, count) = runs.pop_front().unwrap();
                        let (chunk, offset) = chunk_of(start);
                        unsafe { state.free_pages(chunk, offset / PAGE, count) };
                        state.count_free(&heap.holds);
                    }
                    SmallWork(count) => small_work(&mut state, &heap.holds, count),
                }
            }
            drop(state);
            if holds {
                heap.release();
            }
            assert_eq!(heap.lock(0).kept, kept, "with a hold: {holds}");
        }
    }
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn a_turn_keeps_its_pages_until_it_waits_and_then_has_what_it_would_without_holding_any() {
    // Part 1 is one that a thread moved to.
    MOVED.fetch_add(1, Relaxed);
    for part in [0, 1] {
        for checks in [0, 1, 2, 3, HELD_CHECKS - 1] {
            let work = checks * CHECK_EVERY;
            let (heap, in_turn) = (Heap::new(), Heap::new());
            let rounds = |heap: &Heap| {
                let mut state = heap.lock(part);
                (0..5).fold(0, |fresh, _| {
                    let more = piece(&mut state, &heap.holds);
                    small_work(&mut state, &heap.holds, work);
                    fresh + more
                })
            };
            let kept = |heap: &Heap| heap.lock(part).kept;
            in_turn.hold();
            for heap in [&heap, &in_turn] {
                heap.lock(part).block(0);
                rounds(heap);
            }
            rounds(&heap);
            assert_eq!(rounds(&in_turn), 0, "pages went back after {work}");
            in_turn.release();
            assert_eq!(kept(&in_turn), kept(&heap), "a wait after {work}");
            // While it waits, 2 calls end next to each other.
            in_turn.release();
            in_turn.hold();
            rounds(&heap);
            rounds(&in_turn);
            assert_eq!(kept(&in_turn), kept(&heap), "work of {work} in a wait");
            chunks(&in_turn.lock(part));
            in_turn.hold();
            rounds(&in_turn);
            assert_eq!(
                rounds(&in_turn),
                0,
                "pages went back after a wait and {work}"
            );
        }
    }
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn a_long_answer_has_the_pages_it_would_without_a_hold() {
    let kept = [false, true].map(|holds| {
        let heap = Heap::new();
        if holds {
            heap.hold();
        }
        let mut state = heap.lock(0);
        state.block(0);
        piece(&mut state, &heap.holds);
        small_work(&mut state, &heap.holds, (2 * HELD_CHECKS + 4) * CHECK_EVERY);
        state.kept
    });
    assert_eq!(kept, [LEAST_KEPT; 2]);
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn a_turn_that_needs_a_few_pages_again_and_again_keeps_no_others() {
    let heap = Heap::new();
    heap.hold();
    let mut state = heap.lock(0);
    state.block(0);
    piece(&mut state, &heap.holds);
    for _ in 0..HELD_CHECKS {
        let (start, _) = state.pages(12);
        let (chunk, offset) = chunk_of(start);
        unsafe { state.free_pages(chunk, offset / PAGE, 12) };
        state.count_free(&heap.holds);
        small_work(&mut state, &heap.holds, 4 * CHECK_EVERY);
    }
    assert_eq!(state.kept, 12);
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn held_pages_go_back_before_a_mapping_is_made_or_grows() {
    let heap = Heap::new();
    heap.hold();
    heap.lock(0).block(0);
    let hold_pages = || {
        let mut state = heap.lock(0);
        piece(&mut state, &heap.holds);
        small_work(&mut state, &heap.holds, 3 * CHECK_EVERY);
        assert!(state.owed > 0);
    };
    let kept = || heap.lock(0).kept;
    let layout = Layout::from_size_align(CHUNK, 8).unwrap();
    for zeroed in [false, true] {
        hold_pages();
        let mut block = Block::new(&heap, layout, zeroed, 1);
        assert_eq!(kept(), LEAST_KEPT, "zeroed: {zeroed}");
        hold_pages();
        block.resize(&heap, 2 * CHUNK);
        assert_eq!(kept(), LEAST_KEPT, "a larger one, zeroed: {zeroed}");
        block.free(&heap);
    }
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn kept_pages_serve_the_next_piece_and_go_back_when_nothing_needs_them() {
    let heap = Heap::new();
    let small = Layout::from_size_align(40, 8).unwrap();
    // Its slab stays, so the blocks below take no pages.
    let first = Block::new(&heap, small, false, 1);
    // From the second time on, 1 run starts with the pages that stayed.
    for fresh in [6, 5, 5] {
        assert_eq!(piece(&mut heap.lock(0), &heap.holds), fresh);
        for _ in 0..100 {
            assert_eq!(piece(&mut heap.lock(0), &heap.holds), 0);
        }
        assert_eq!(heap.lock(0).kept, 52);
        for _ in 0..3 * CHECK_EVERY {
            Block::new(&heap, small, false, 2).free(&heap);
        }
        assert_eq!(heap.lock(0).kept, LEAST_KEPT);
        chunks(&heap.lock(0));
    }
    first.free(&heap);
}

#[test]
fn a_run_of_allocations_or_frees_gives_no_pages_back() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(256, 8).unwrap();
    for _ in 0..4 {
        let blocks: Vec<Block> = (0..5 * CHECK_EVERY)
            .map(|at| Block::new(&heap, layout, false, at as u8))
            .collect();
        blocks.into_iter().for_each(|block| block.free(&heap));
        assert_eq!(heap.lock(0).kept, 5 * CHECK_EVERY * 256 / PAGE);
    }
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn what_goes_back_is_what_was_asked_for() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(MOST_KEPT / 4 * PAGE, 8).unwrap();
    let blocks: Vec<Block> = (0..5)
        .map(|at| Block::new(&heap, layout, false, at + 1))
        .collect();
    blocks.into_iter().for_each(|block| block.free(&heap));
    let mut state = heap.lock(0);
    assert_eq!(state.kept, KEPT_LEFT);
    state.give_back(10, 1);
    assert_eq!(state.kept, KEPT_LEFT - 10);
    chunks(&state);
}

#[test]
fn pages_that_linux_does_not_take_back_are_cleared_before_use() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(5 * PAGE, 8).unwrap();
    Block::new(&heap, layout, false, 255).free(&heap);
    system::LOCKED.set(true);
    let mut state = heap.lock(0);
    let kept = state.kept;
    state.give_back(kept, 1);
    drop(state);
    system::LOCKED.set(false);
    Block::new(&heap, layout, true, 1).free(&heap);
}

#[test]
fn locked_memory_is_asked_back_once_and_goes_with_its_chunk() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(LARGEST_RUN * PAGE, 8).unwrap();
    // 3 fit in a chunk.
    let blocks: Vec<Block> = (0..6)
        .map(|at| Block::new(&heap, layout, false, at + 1))
        .collect();
    let kept = blocks.into_iter().enumerate().map(|(at, block)| {
        // The 2nd free is the first with too many kept pages. Later Linux would take them.
        system::LOCKED.set(at == 1);
        block.free(&heap);
        system::LOCKED.set(false);
        heap.lock(0).kept / LARGEST_RUN
    });
    assert_eq!(kept.collect::<Vec<_>>(), [1, 2, 3, 4, 5, 3]);
}

/// A run of 5 pages in each of 2 chunks that are else full, first the one in the older chunk.
fn a_run_in_each_of_2_chunks(heap: &Heap) -> (Vec<Block>, [Block; 2]) {
    let new = |pages| {
        let layout = Layout::from_size_align(pages * PAGE, 8).unwrap();
        Block::new(heap, layout, false, 1)
    };
    let mut others = Vec::new();
    let runs = [(); 2].map(|()| {
        let run = new(5);
        others.extend([new(LARGEST_RUN), new(LARGEST_RUN), new(LARGEST_RUN)]);
        others.push(new(PAGES - HEAD - 5 - 3 * LARGEST_RUN));
        run
    });
    assert_eq!(chunks(&heap.lock(0)), 2);
    (others, runs)
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn kept_pages_of_an_old_chunk_serve_before_new_ones() {
    let heap = Heap::new();
    let (others, [old, young]) = a_run_in_each_of_2_chunks(&heap);
    let (layout, start) = (old.layout, old.start);
    young.free(&heap);
    heap.lock(0).give_back(5, 1);
    old.free(&heap);
    let again = Block::new(&heap, layout, false, 2);
    assert_eq!(again.start, start);
    again.free(&heap);
    others.into_iter().for_each(|block| block.free(&heap));
    check_empty(&heap);
}

#[cfg_attr(miri, ignore = "no page goes back")]
#[test]
fn an_empty_chunk_goes_although_it_holds_no_pages() {
    let heap = Heap::new();
    let (mut others, [old, young]) = a_run_in_each_of_2_chunks(&heap);
    let of_young = others.split_off(others.len() / 2);
    let empty = |run: Block, others: Vec<Block>| {
        run.free(&heap);
        others.into_iter().for_each(|block| block.free(&heap));
        let mut state = heap.lock(0);
        let kept = state.kept;
        state.give_back(kept, 1);
        chunks(&state)
    };
    assert_eq!(empty(old, others), 2);
    assert_eq!(empty(young, of_young), 1);
}

/// The variable that names the case for `alone`.
const CASE: &str = "CIELR_HEAP_TEST_CASE";

/// Runs a case of a test in a process of its own.
fn alone(test: &str, case: &str) -> ExitStatus {
    let mut child = Command::new(env::current_exe().unwrap());
    child.args([
        "--exact",
        "--test-threads=1",
        &format!("heap::tests::{test}"),
    ]);
    child.env(CASE, case).output().unwrap().status
}

#[cfg_attr(miri, ignore = "it starts a process")]
#[test]
fn a_wrong_free_or_count_ends_the_process() {
    use std::os::unix::process::ExitStatusExt;
    let Ok(case) = env::var(CASE) else {
        for case in [
            "block twice",
            "pages twice",
            "pages as a block",
            "last pages",
            "a count",
        ] {
            // The release build checks no count, and the recorder of the function list runs its tests.
            if case == "a count" && !cfg!(debug_assertions) {
                continue;
            }
            let status = alone("a_wrong_free_or_count_ends_the_process", case);
            assert_eq!(status.signal(), Some(libc::SIGABRT), "{case}");
        }
        return;
    };
    let heap = Heap::new();
    let layout = |size| Layout::from_size_align(size, 8).unwrap();
    // With other blocks in the slab and the chunk, both stay.
    let _others = [40, 20_000].map(|size| Block::new(&heap, layout(size), false, 1));
    let free = |size, freed: &[usize]| unsafe {
        let block = heap.alloc(layout(size));
        for size in freed {
            heap.dealloc(block, layout(*size));
        }
    };
    match case.as_str() {
        "block twice" => free(40, &[40, 40]),
        "pages twice" => free(20_000, &[20_000, 20_000]),
        "pages as a block" => free(20_000, &[16]),
        "last pages" => unsafe {
            let chunk = heap.lock(0).chunks;
            let last = chunk.cast::<u8>().add(CHUNK - PAGE);
            heap.dealloc(last, layout(2 * PAGE));
        },
        "a count" => {
            free(20_000, &[20_000]);
            heap.lock(0).kept = 1;
            free(20_000, &[]);
        }
        _ => {}
    }
}

#[cfg_attr(miri, ignore = "it starts a process")]
#[test]
fn mappings_take_and_return_exactly_their_size() {
    if env::var(CASE).is_err() {
        assert!(alone("mappings_take_and_return_exactly_their_size", "").success());
        return;
    }
    let mapped = || {
        let sizes = fs::read_to_string("/proc/self/statm").unwrap();
        sizes.split(' ').next().unwrap().parse::<usize>().unwrap()
    };
    let before = mapped();
    unsafe {
        for (size, align) in [
            (3 * CHUNK, 16),
            (CHUNK, CHUNK),
            (PAGE, 2 * PAGE),
            (9, 4 * CHUNK),
        ] {
            let starts = [(); 3].map(|()| system::map(size, align));
            assert_eq!(mapped(), before + 3 * size.div_ceil(PAGE));
            for start in starts {
                system::unmap(start, size, align);
            }
            assert_eq!(mapped(), before);
        }
    }
}

/// Runs `call` while Linux has no memory. It may only use `heap`, since the tests run on one too.
fn without_memory(call: impl FnOnce() -> *mut u8) {
    system::FULL.set(true);
    let start = call();
    system::FULL.set(false);
    assert!(start.is_null());
}

#[test]
fn without_memory_calls_return_null_and_leave_blocks_alone() {
    let layout = |size, align| Layout::from_size_align(size, align).unwrap();
    let sizes = [10, 700, 9 * PAGE, 3 * CHUNK];
    let heap = Heap::new();
    for size in sizes {
        without_memory(|| unsafe { heap.alloc(layout(size, 8)) });
        without_memory(|| unsafe { heap.alloc_zeroed(layout(size, 8)) });
        without_memory(|| unsafe { heap.alloc(layout(size, 2 * PAGE)) });
    }
    let mut blocks: Vec<Block> = (sizes.iter())
        .map(|size| Block::new(&heap, layout(*size, 8), false, 9))
        .collect();
    for block in &blocks {
        without_memory(|| unsafe { heap.realloc(block.start, block.layout, 9 * CHUNK) });
        block.check(block.layout.size());
    }
    // The chunk still has room.
    let small = Block::new(&heap, layout(700, 8), true, 1);
    small.free(&heap);
    for block in &mut blocks {
        block.resize(&heap, 4 * CHUNK);
    }
    blocks.into_iter().for_each(|block| block.free(&heap));
    chunks(&heap.lock(0));
}

/// Linux can refuse it although it has memory, for example when it split the mapping.
#[test]
fn a_mapping_that_linux_does_not_resize_moves_to_a_new_one() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(3 * CHUNK, 8).unwrap();
    let mut block = Block::new(&heap, layout, false, 3);
    system::FIXED.set(true);
    let (start, size) = (block.start, 5 * CHUNK);
    block.resize(&heap, size);
    assert_ne!(block.start, start);
    block.resize(&heap, 2 * CHUNK);
    system::FIXED.set(false);
    block.free(&heap);
}

#[cfg(not(miri))]
#[test]
fn a_mapping_that_linux_does_not_unmap_holds_no_memory() {
    let heap = Heap::new();
    let layout = Layout::from_size_align(3 * CHUNK, 8).unwrap();
    let block = Block::new(&heap, layout, false, 3);
    let start = block.start.cast();
    let held = || {
        let mut pages = [0; 3 * PAGES];
        assert_eq!(
            unsafe { libc::mincore(start, 3 * CHUNK, pages.as_mut_ptr()) },
            0
        );
        pages.iter().filter(|page| **page & 1 == 1).count()
    };
    assert_eq!(held(), 3 * PAGES);
    system::STUCK.set(true);
    block.free(&heap);
    system::STUCK.set(false);
    assert_eq!(held(), 0);
    unsafe { system::unmap(start.cast(), 3 * CHUNK, PAGE) };
}

/// Miri stops at arithmetic with a pointer to memory that is gone. It knows no unmapping of a part, so
/// here all of it goes with the first one.
#[test]
fn a_mapping_is_not_touched_after_a_part_of_it_went() {
    let (size, align) = (2 * PAGE, 4 * PAGE);
    let all = Layout::from_size_align(8 * PAGE, align).unwrap();
    for skipped in 0..4 {
        let base = unsafe { System.alloc(all) };
        let gone = RefCell::new(Vec::new());
        let place = unsafe {
            let start = base.add(skipped * PAGE);
            system::trim(start, size, align - PAGE, align, |start, size| {
                if gone.borrow().is_empty() {
                    System.dealloc(base, all);
                }
                gone.borrow_mut()
                    .push(((start.addr() - base.addr()) / PAGE, size / PAGE));
            })
        };
        let first = if skipped == 0 { 0 } else { 4 };
        assert_eq!(place.addr() - base.addr(), first * PAGE);
        let mut expected = vec![(skipped, first - skipped), (first + 2, skipped + 3 - first)];
        expected.retain(|(_, pages)| *pages > 0);
        assert_eq!(gone.into_inner(), expected);
    }
}

#[test]
fn blocks_have_their_alignment() {
    let heap = Heap::new();
    for align in [0, 3, 4, 5, 7, 8, 11, 12, 13, 20, 21].map(|bits| 1 << bits) {
        let blocks: Vec<Block> = [1, 24, 100, 700, 3000, 5000, 70_000, 300_000]
            .into_iter()
            .flat_map(|size| [size; 3])
            .map(|size| Layout::from_size_align(size, align).unwrap())
            .map(|layout| Block::new(&heap, layout, align % 3 == 1, 5))
            .collect();
        for (at, mut block) in blocks.into_iter().enumerate() {
            block.resize(&heap, [40, 900, 6000, 90_000, 400_000][at % 5]);
            block.free(&heap);
        }
    }
    let nothing = Layout::from_size_align(0, PAGE).unwrap();
    let block = Block::new(&heap, nothing, false, 5);
    chunks(&heap.lock(0));
    block.free(&heap);
    chunks(&heap.lock(0));
}

#[test]
fn bits_find_runs_across_words() {
    let mut bits = Bits::EMPTY;
    assert_eq!(bits.run(0), None);
    bits.set(3, 2);
    bits.set(60, 70);
    bits.set(250, 6);
    assert_eq!(bits.run(0), Some((3, 2)));
    assert_eq!(bits.run(5), Some((60, 70)));
    assert_eq!(bits.run(130), Some((250, 6)));
    assert_eq!(bits.run(256), None);
    assert_eq!(bits.fit(3), Some(60));
    assert_eq!(bits.fit(71), None);
    assert_eq!(bits.count(0, 256), 78);
    bits.clear(4, 100);
    assert_eq!((bits.take(), bits.take()), (Some(3), Some(104)));
    assert_eq!(Bits::first(256).run(0), Some((0, 256)));
}

#[test]
fn c_gets_blocks_that_keep_their_size() {
    unsafe {
        let mut memory = c::strdup(c"cielR".as_ptr()).cast::<u8>();
        for size in [6, 700, 9 * PAGE, 3 * CHUNK, 9 * PAGE, 6] {
            memory = c::realloc(memory.cast(), size).cast();
            assert_eq!(c::malloc_usable_size(memory.cast()), size);
            assert!(memory.addr().is_multiple_of(16));
            memory.add(6).write_bytes(9, size - 6);
            assert_eq!(slice::from_raw_parts(memory, 6), b"cielR\0");
        }
        c::free(memory.cast());

        for size in [40, 5000] {
            let zeros = c::calloc(3, size).cast::<u8>();
            assert!(
                slice::from_raw_parts(zeros, 3 * size)
                    .iter()
                    .all(|byte| *byte == 0)
            );
            c::free(zeros.cast());
        }

        for align in [8, 64, PAGE, 2 * CHUNK] {
            let mut memory = null_mut();
            assert_eq!(c::posix_memalign(&mut memory, align, 100), 0);
            memory.write_bytes(7, 100);
            memory = c::realloc(memory, 5000);
            assert!(memory.addr().is_multiple_of(align));
            assert_eq!(c::malloc_usable_size(memory), 5000);
            assert_eq!(slice::from_raw_parts(memory.cast::<u8>(), 100), [7; 100]);
            c::free(memory);
        }
        for align in [0, 4, 24] {
            assert_eq!(c::posix_memalign(&mut null_mut(), align, 9), libc::EINVAL);
        }
        *libc::__errno_location() = 0;
        let refused = c::posix_memalign(&mut null_mut(), 64, usize::MAX);
        assert_eq!((refused, *libc::__errno_location()), (libc::ENOMEM, 0));

        // LLVM drops a `calloc` nobody uses, and takes it for one that succeeded.
        assert!(black_box(c::calloc(usize::MAX, 2)).is_null());
        assert_eq!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::OutOfMemory
        );
        c::free(c::malloc(0));
        assert!(black_box(c::realloc(c::malloc(9), 0)).is_null());
        c::free(c::malloc(usize::MAX));
    }
}
