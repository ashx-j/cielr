//! Stdin or stdout of `cielr acp` when it is a pipe or a socket: reads and writes that end with
//! `WouldBlock` when there is no data or no room, so the runtime's thread can make them.
//!
//! On a pipe they can still wait for its lock, which the other end holds while it copies. That is
//! short, but for a client that joins the pipe to a socket with `splice`, as `pv` and Rust's
//! `io::copy` do: it holds the lock while the socket has no room, or no data for stdin. A write then
//! holds the runtime until there is room, and `Out` leaves the later ones to its thread. A read
//! holds it until the client sends more. Sockets, which Node gives its children, have no such lock.
//!
//! `O_NONBLOCK` belongs to the open file description, which the client and every process that
//! inherited the stream share, so cielR never sets it there. It opens a pipe a second time, for
//! a description of its own, and asks a socket for each call.

use std::fs::{File, OpenOptions, read_link};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use libc::{F_GETFL, O_ACCMODE, O_DIRECT, O_NONBLOCK, O_RDONLY, O_WRONLY, c_int};

pub enum NonBlocking {
    Pipe(File),
    Socket(OwnedFd),
}

impl NonBlocking {
    /// The read end `fd`. `None` where reads have to wait: for a file, a terminal or a named
    /// pipe, without `/proc`, or when the pipe is another user's or opened in an unusual mode.
    pub fn read_end(fd: BorrowedFd<'_>) -> Option<NonBlocking> {
        NonBlocking::open(fd, O_RDONLY)
    }

    /// The write end `fd`, as `read_end`.
    pub fn write_end(fd: BorrowedFd<'_>) -> Option<NonBlocking> {
        NonBlocking::open(fd, O_WRONLY)
    }

    fn open(fd: BorrowedFd<'_>, access: c_int) -> Option<NonBlocking> {
        let link = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let target = read_link(&link).ok()?;
        // A named pipe has a path here. Opened again after its writer left, it would never
        // become readable, so its end would not be seen.
        let target = target.to_str()?;
        if target.starts_with("pipe:") {
            // SAFETY: `F_GETFL` only reads the flags of an open descriptor.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), F_GETFL) };
            // A pipe opened again has none of the client's flags. With `O_DIRECT` each write is a
            // packet, and in another access mode `fd` may not even allow what cielR needs.
            if flags & (O_ACCMODE | O_DIRECT) != access {
                return None;
            }
            let pipe = OpenOptions::new()
                .read(access == O_RDONLY)
                .write(access == O_WRONLY)
                .custom_flags(O_NONBLOCK)
                .open(link);
            Some(NonBlocking::Pipe(pipe.ok()?))
        } else if target.starts_with("socket:") {
            Some(NonBlocking::Socket(fd.try_clone_to_owned().ok()?))
        } else {
            None
        }
    }
}

impl Read for NonBlocking {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            NonBlocking::Pipe(pipe) => pipe.read(buffer),
            NonBlocking::Socket(socket) => {
                let (at, len) = (buffer.as_mut_ptr().cast(), buffer.len());
                // SAFETY: `at` and `len` are the caller's buffer.
                transferred(unsafe { libc::recv(socket.as_raw_fd(), at, len, libc::MSG_DONTWAIT) })
            }
        }
    }
}

impl Write for NonBlocking {
    /// Writes as much of `bytes` as the other end has room for.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            NonBlocking::Pipe(pipe) => pipe.write(bytes),
            NonBlocking::Socket(socket) => {
                let (at, len) = (bytes.as_ptr().cast(), bytes.len());
                let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                // SAFETY: `at` and `len` are the caller's bytes.
                transferred(unsafe { libc::send(socket.as_raw_fd(), at, len, flags) })
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for NonBlocking {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            NonBlocking::Pipe(pipe) => pipe.as_fd().as_raw_fd(),
            NonBlocking::Socket(socket) => socket.as_raw_fd(),
        }
    }
}

/// The bytes a system call read or wrote, or the error it set.
fn transferred(returned: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(returned).map_err(|_| io::Error::last_os_error())
}
