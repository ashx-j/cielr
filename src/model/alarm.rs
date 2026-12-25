//! The deadline of a model stream, which moves with every event and almost never passes.
//!
//! On Linux it is a timer of the kernel's, which `epoll` watches like a socket. A timer of tokio's
//! gives every wait of the runtime a timeout instead, which Linux sets and removes for each piece
//! of a streamed answer.

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
use std::pin::Pin;

#[cfg(target_os = "linux")]
use tokio::io::{Interest, unix::AsyncFd};
use tokio::time::{Instant, Sleep, sleep_until};

pub struct Alarm {
    deadline: Instant,
    timer: Timer,
}

enum Timer {
    #[cfg(target_os = "linux")]
    Kernel(AsyncFd<File>),
    Tokio(Pin<Box<Sleep>>),
}

impl Alarm {
    /// Call it in the runtime.
    pub fn at(deadline: Instant) -> Alarm {
        // A filter of system calls or the limit of descriptors can refuse it.
        #[cfg(target_os = "linux")]
        if let Ok(timer) = kernel_timer(deadline) {
            let timer = Timer::Kernel(timer);
            return Alarm { deadline, timer };
        }
        Alarm::of_tokio(deadline)
    }

    fn of_tokio(deadline: Instant) -> Alarm {
        let timer = Timer::Tokio(Box::pin(sleep_until(deadline)));
        Alarm { deadline, timer }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn set(&mut self, deadline: Instant) {
        self.deadline = deadline;
        match &mut self.timer {
            #[cfg(target_os = "linux")]
            Timer::Kernel(timer) => {
                if arm(timer.get_ref(), deadline).is_err() {
                    *self = Alarm::of_tokio(deadline);
                }
            }
            Timer::Tokio(sleep) => sleep.as_mut().reset(deadline),
        }
    }

    /// Waits for the deadline. After it, `set` comes before the next call. Dropping the future
    /// loses nothing.
    pub async fn passed(&mut self) {
        match &mut self.timer {
            #[cfg(target_os = "linux")]
            Timer::Kernel(timer) => std::future::poll_fn(|cx| expired(timer, cx)).await,
            Timer::Tokio(sleep) => sleep.as_mut().await,
        }
    }
}

/// A timer on the clock that `Instant` reads, which stands still while the machine sleeps.
#[cfg(target_os = "linux")]
fn kernel_timer(deadline: Instant) -> io::Result<AsyncFd<File>> {
    let flags = libc::TFD_NONBLOCK | libc::TFD_CLOEXEC;
    // SAFETY: the call takes no pointers.
    let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new, so nothing else owns it.
    let timer = unsafe { File::from_raw_fd(fd) };
    arm(&timer, deadline)?;
    // SAFETY: `timer` owns its descriptor and keeps the same one until it is dropped.
    let watched = unsafe { AsyncFd::register_with_interest(timer, Interest::READABLE) };
    Ok(watched?)
}

#[cfg(target_os = "linux")]
fn arm(timer: &File, deadline: Instant) -> io::Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    let once = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let at = libc::itimerspec {
        it_interval: once,
        it_value: libc::timespec {
            tv_sec: left.as_secs() as _,
            // 0 in both would stop the timer.
            tv_nsec: left.subsec_nanos().max(1).into(),
        },
    };
    // SAFETY: `at` outlives the call, and the old time may be null.
    let set = unsafe { libc::timerfd_settime(timer.as_raw_fd(), 0, &at, std::ptr::null_mut()) };
    if set == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reads the timer, because the runtime may still know of an expiry from before it was set again.
#[cfg(target_os = "linux")]
fn expired(timer: &AsyncFd<File>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
    loop {
        // An error means that the runtime ends.
        let Ok(mut ready) = std::task::ready!(timer.poll_read_ready(cx)) else {
            return std::task::Poll::Ready(());
        };
        if ready
            .try_io(|timer| timer.get_ref().read(&mut [0; 8]))
            .is_ok()
        {
            return std::task::Poll::Ready(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::sleep;

    use super::*;
    use crate::model::testkit::run;

    #[test]
    fn an_alarm_that_went_off_unseen_and_is_set_again_waits_for_the_new_deadline() {
        run(Duration::from_secs(10), async {
            for of in [Alarm::at, Alarm::of_tokio] {
                let start = Instant::now();
                let mut alarm = of(start + Duration::from_millis(20));
                sleep(Duration::from_millis(60)).await;
                for deadline in [200, 300] {
                    alarm.set(start + Duration::from_millis(deadline));
                    alarm.passed().await;
                    let late = start.elapsed().as_millis() as u64 - deadline;
                    assert!(late < 150, "{late} ms late");
                }
                alarm.set(start);
                alarm.passed().await;
            }
        });
    }
}
