//! Where cielR has no heap of its own, nothing holds pages for a turn.

pub struct Heap;

impl Heap {
    pub const fn new() -> Heap {
        Heap
    }

    pub fn hold(&self) {}

    pub fn release(&self) {}
}
