//! The signals that ask cielR to end. tokio's `signal` does the same with a table of all 64 signals,
//! which costs each thread 26 KiB, and looks for one at each wakeup of the runtime.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// A bit for each signal that came and that [`Signals::next`] did not return yet.
static CAME: AtomicU32 = AtomicU32::new(0);

/// An `eventfd` that the handler writes to. It is never closed, so that write cannot fail and change
/// the `errno` of the code it interrupts.
static WAKE: OnceLock<File> = OnceLock::new();

pub struct Signals(AsyncFd<BorrowedFd<'static>>);

/// A child runs it too between its fork and its exec. Its copy of `CAME` is its own, so a signal to it
/// only wakes cielR for nothing.
extern "C" fn came(signal: libc::c_int) {
    CAME.fetch_or(1 << signal, Ordering::SeqCst);
    if let Some(mut wake) = WAKE.get() {
        let _ = wake.write(&1_u64.to_ne_bytes());
    }
}

impl Signals {
    /// Takes `signals` from now on, in place of the end of the process.
    pub fn handle(signals: &[libc::c_int]) -> io::Result<Signals> {
        if WAKE.get().is_none() {
            // SAFETY: the call takes no pointers.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the file descriptor is new, so nothing else owns it.
            let _ = WAKE.set(unsafe { File::from_raw_fd(fd) });
        }
        let wake = WAKE.get().expect("it was set above").as_fd();
        // SAFETY: `WAKE` is never closed.
        let wake = unsafe { AsyncFd::register_with_interest(wake, Interest::READABLE) }?;
        for signal in signals {
            let handler = came as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: `came` calls only `write` and changes only an atomic, as a handler may.
            if unsafe { libc::signal(*signal, handler) } == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Signals(wake))
    }

    /// Whether cielR was started to ignore `signal`, as `nohup` does with a closed terminal.
    pub fn ignored(signal: libc::c_int) -> bool {
        // SAFETY: zeros are a valid `sigaction`, which the kernel fills, and nothing changes.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut now);
            now.sa_sigaction == libc::SIG_IGN
        }
    }

    /// Completes at the next signal. The same one twice before that counts once.
    pub async fn next(&mut self) {
        loop {
            let came = CAME.load(Ordering::SeqCst);
            if came != 0 {
                CAME.fetch_and(!(1 << came.trailing_zeros()), Ordering::SeqCst);
                return;
            }
            // The `eventfd` is never read: each write to it makes it ready again.
            match self.0.readable().await {
                Ok(mut ready) => ready.clear_ready(),
                // The runtime ends.
                Err(_) => std::future::pending().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    use super::Signals;
    use crate::tools::test_support::run_test;

    /// The signals are ones that nothing else in the tests' process sends.
    #[test]
    fn each_signal_completes_one_next_and_a_wakeup_without_one_none() {
        run_test(Duration::from_secs(10), async {
            let mut signals = Signals::handle(&[libc::SIGUSR2, libc::SIGWINCH]).unwrap();
            let wait = Duration::from_millis(50);
            for _ in 0..3 {
                for signal in [libc::SIGUSR2, libc::SIGUSR2, libc::SIGWINCH] {
                    // SAFETY: the signal has a handler.
                    assert_eq!(unsafe { libc::raise(signal) }, 0);
                }
                signals.next().await;
                signals.next().await;
                // What a child does that gets a signal before its exec.
                let mut wake = super::WAKE.get().unwrap();
                wake.write_all(&1_u64.to_ne_bytes()).unwrap();
                assert!(tokio::time::timeout(wait, signals.next()).await.is_err());
            }
        });
    }
}
