//! The small interface cielR would use. Each file implements all of it.
use std::io;

#[cfg(feature = "own")]
#[path = "own.rs"]
mod imp;
#[cfg(feature = "smol")]
#[path = "smol.rs"]
mod imp;
#[cfg(any(feature = "today", feature = "tuned"))]
#[path = "tokio.rs"]
mod imp;

pub use imp::*;

/// How long an idle helper thread lives.
#[allow(dead_code)]
pub const KEEP_MS: u64 = 1000;

/// Reads a descriptor that may lack `O_NONBLOCK` without ever waiting on it.
#[allow(dead_code)]
fn read_fd(fd: i32, into: &mut [u8]) -> io::Result<usize> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: 1 entry, no wait.
    if unsafe { libc::poll(&mut poll, 1, 0) } == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    // SAFETY: `into` is writable for its length.
    let read = unsafe { libc::read(fd, into.as_mut_ptr().cast(), into.len()) };
    if read < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(read as usize)
    }
}
