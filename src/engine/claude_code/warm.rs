//! The machine's warm slots: lock files that say how many idle Claude Code processes wait for
//! another prompt, across every cielR process ("When the process runs" in
//! `reference/claude-route.md`).

use std::fs::File;
use std::path::Path;

use crate::limits::WARM_CLAUDE_CODE_PER_MACHINE;
use crate::session::{private_dir, private_file};

/// A held slot, freed when dropped, also by the end of the process that holds it.
pub struct WarmSlot(#[expect(dead_code, reason = "held for its lock")] File);

/// Takes a free slot in cielR's folder `home`. `None` when every slot is taken, or the lock
/// files cannot be used. Does file work and never waits for a slot.
pub fn take(home: &Path) -> Option<WarmSlot> {
    let dir = home.join("warm");
    private_dir(&dir).ok()?;
    (0..WARM_CLAUDE_CODE_PER_MACHINE).find_map(|slot| {
        let file = private_file()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("slot-{slot}.lock")))
            .ok()?;
        file.try_lock().ok()?;
        Some(WarmSlot(file))
    })
}
