//! Stdin or stdout of `cielr acp` when it is a socket, as Node gives its children: reads and writes
//! that end with `WouldBlock` when there is no data or no room, so the runtime's thread can make
//! them. A client on sockets saves 2 thread switches with every line, a client on pipes nothing.
//!
//! On a pipe there is no such call. Before Linux looks at any flag it waits for the pipe's lock, and
//! a client that joins the pipe to a socket with `splice`, as `pv` and Rust's `io::copy` do, holds
//! that while its socket has no room or no data. So `stdio` leaves pipes to its threads.
//!
//! `O_NONBLOCK` belongs to the open file description, which the client and every process that
//! inherited the stream share. So cielR never sets it there, and asks for each call.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt;

pub struct Socket(OwnedFd);

impl Socket {
    /// `None` when `fd` is something else.
    pub fn of(fd: BorrowedFd<'_>) -> Option<Socket> {
        let file = File::from(fd.try_clone_to_owned().ok()?);
        let kind = file.metadata().ok()?.file_type();
        kind.is_socket().then(|| Socket(file.into()))
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let (at, len) = (buffer.as_mut_ptr().cast(), buffer.len());
        // SAFETY: `at` and `len` are the caller's buffer.
        transferred(unsafe { libc::recv(self.as_raw_fd(), at, len, libc::MSG_DONTWAIT) })
    }
}

impl Write for Socket {
    /// Writes as much of `bytes` as the other end has room for.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let (at, len) = (bytes.as_ptr().cast(), bytes.len());
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        // SAFETY: `at` and `len` are the caller's bytes.
        transferred(unsafe { libc::send(self.as_raw_fd(), at, len, flags) })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// The bytes a system call read or wrote, or the error it set.
fn transferred(returned: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(returned).map_err(|_| io::Error::last_os_error())
}
