use std::alloc::{GlobalAlloc, Layout};
use std::thread;

use super::{
    Bits, CHECK_EVERY, CHUNK, CLASSES, HEAD, Heap, LARGEST_RUN, MOST_KEPT, PAGE, PAGES, START,
    State, chunk_of, system,
};

const STEPS: usize = if cfg!(miri) { 400 } else { 20_000 };

/// The heap of a process never ends, the ones here do.
impl Drop for Heap {
    fn drop(&mut self) {
        let mut chunk = self.lock().chunks;
        while !chunk.is_null() {
            unsafe {
                let next = (*chunk).next;
                system::unmap(chunk.cast(), CHUNK, CHUNK);
                chunk = next;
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
            assert!(block.bytes() == vec![0; layout.size()]);
        }
        block.fill();
        block
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.start, self.layout.size()) }
    }

    fn fill(&self) {
        unsafe { self.start.write_bytes(self.mark, self.layout.size()) };
    }

    fn resize(&mut self, heap: &Heap, size: usize) {
        self.check(self.layout.size());
        let kept = self.layout.size().min(size);
        self.start = unsafe { heap.realloc(self.start, self.layout, size) };
        assert!(self.start.addr().is_multiple_of(self.layout.align()));
        self.layout = Layout::from_size_align(size, self.layout.align()).unwrap();
        self.check(kept);
        self.fill();
    }

    fn check(&self, len: usize) {
        assert!(self.bytes()[..len] == vec![self.mark; len]);
    }

    fn free(self, heap: &Heap) {
        self.check(self.layout.size());
        unsafe { heap.dealloc(self.start, self.layout) };
    }
}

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
    }
    for block in blocks {
        block.free(heap);
    }
}

/// The chunks of a heap, after a check of its counts.
fn chunks(state: &State) -> usize {
    let (mut chunks, mut kept) = (0, 0);
    let mut chunk = state.chunks;
    while !chunk.is_null() {
        let head = unsafe { &*chunk };
        assert_eq!(head.free.count(0, PAGES), head.free_pages);
        kept += head.kept.count(0, PAGES);
        chunks += 1;
        chunk = head.next;
    }
    assert_eq!(kept, state.kept);
    assert!(state.unneeded <= kept && kept <= MOST_KEPT);
    chunks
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
    let mut state = heap.lock();
    assert!(state.slabs.iter().all(|slab| slab.is_null()));
    unsafe {
        let kept = state.kept;
        state.give_back(kept);
    }
    assert_eq!(chunks(&state), 1);
    assert_eq!(unsafe { (*state.chunks).free_pages }, PAGES - HEAD);
}

#[test]
fn blocks_of_every_class_fill_their_slabs() {
    let heap = Heap::new();
    let mut last = 0;
    for (size, pages) in CLASSES {
        let layout = |size| Layout::from_size_align(size, 8).unwrap();
        let count = pages * PAGE / size;
        assert!(count <= 256);
        let blocks: Vec<Block> = (0..count)
            .map(|at| {
                Block::new(
                    &heap,
                    layout(if at == 0 { last + 1 } else { size }),
                    false,
                    at as u8,
                )
            })
            .collect();
        let taken = PAGES - HEAD - unsafe { (*heap.lock().chunks).free_pages };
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
    chunks(&heap.lock());
}

#[test]
#[cfg_attr(miri, ignore = "it asks Linux which pages have memory")]
fn memory_for_the_start_comes_at_once_and_goes_back_when_nothing_needs_it() {
    let heap = Heap::new();
    heap.fill_for_start();
    assert!(heap.lock().chunks.is_null());
    let small = Layout::from_size_align(40, 8).unwrap();
    let first = Block::new(&heap, small, false, 1);
    heap.fill_for_start();
    let chunk = heap.lock().chunks;
    let filled = START - HEAD - 1;
    assert_eq!(heap.lock().kept, filled);
    let mut resident = [0; PAGES];
    let found = unsafe { libc::mincore(chunk.cast(), CHUNK, resident.as_mut_ptr()) };
    assert_eq!(found, 0);
    let filled_pages = (HEAD..PAGES).filter(|page| resident[*page] & 1 == 1);
    assert!(filled_pages.eq(HEAD..START));
    // A zeroed block in them, as in any page that was used.
    let page = Layout::from_size_align(PAGE, 8).unwrap();
    let block = Block::new(&heap, page, true, 2);
    assert_eq!(heap.lock().kept, filled - 1);
    block.free(&heap);
    for _ in 0..2 * CHECK_EVERY {
        Block::new(&heap, small, false, 3).free(&heap);
    }
    assert_eq!(heap.lock().kept, 0);
    chunks(&heap.lock());
    first.free(&heap);
}

/// Takes and drops the buffers a piece of a request needs, and says how many got fresh memory.
fn piece(state: &mut State) -> usize {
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
            state.count_free();
        }
    }
    fresh
}

#[test]
fn kept_pages_serve_the_next_piece_and_go_back_when_nothing_needs_them() {
    let heap = Heap::new();
    let small = Layout::from_size_align(40, 8).unwrap();
    // Its slab stays, so the blocks below take no pages.
    let first = Block::new(&heap, small, false, 1);
    for _ in 0..3 {
        assert_eq!(piece(&mut heap.lock()), 6);
        for _ in 0..100 {
            assert_eq!(piece(&mut heap.lock()), 0);
        }
        assert_eq!(heap.lock().kept, 52);
        for _ in 0..2 * CHECK_EVERY {
            Block::new(&heap, small, false, 2).free(&heap);
        }
        assert_eq!(heap.lock().kept, 0);
        chunks(&heap.lock());
    }
    first.free(&heap);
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
    chunks(&heap.lock());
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
    chunks(&heap.lock());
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
