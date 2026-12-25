//! Stdin or stdout of `cielr acp` when it is a pipe or a socket: reads and writes that end with
//! `WouldBlock` when there is no data or no room, so the runtime's thread can make them.
//!
//! On a pipe they can still wait for its lock, which the client holds while it copies, page faults
//! on its own buffer included. Sockets, which Node gives its children, have no such wait.
//!
//! `O_NONBLOCK` belongs to the open file description, which the client and every process that
//! inherited the stream share, so cielR never sets it there. It opens a pipe a second time, for
//! a description of its own, and asks a socket for each call.

use std::fs::{File, OpenOptions, read_link};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

pub enum NonBlocking {
    Pipe(File),
    Socket(OwnedFd),
}

impl NonBlocking {
    /// The read end `fd`. `None` where reads have to wait: for a file, a terminal or a named
    /// pipe, without `/proc`, or when the pipe is another user's.
    pub fn read_end(fd: BorrowedFd<'_>) -> Option<NonBlocking> {
        NonBlocking::open(fd, OpenOptions::new().read(true))
    }

    /// The write end `fd`, as `read_end`.
    pub fn write_end(fd: BorrowedFd<'_>) -> Option<NonBlocking> {
        NonBlocking::open(fd, OpenOptions::new().write(true))
    }

    fn open(fd: BorrowedFd<'_>, access: &mut OpenOptions) -> Option<NonBlocking> {
        let link = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let target = read_link(&link).ok()?;
        // A named pipe has a path here. Opened again after its writer left, it would never
        // become readable, so its end would not be seen.
        let target = target.to_str()?;
        if target.starts_with("pipe:") {
            let pipe = access.custom_flags(libc::O_NONBLOCK).open(link).ok()?;
            Some(NonBlocking::Pipe(pipe))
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
