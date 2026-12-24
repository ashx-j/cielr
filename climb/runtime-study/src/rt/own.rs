//! cielR's own runtime for Linux: 1 thread that runs tasks, `epoll`, a sorted list of timers,
//! `pidfd` for children, a signal handler that writes to the same `eventfd` as other threads, and
//! helper threads that end when idle.
//!
//! - A task's future stays in the runtime, on its thread. A waker holds only the task's number, so
//!   it may go to any thread and outlive the task.
//! - Every wake sets the task's `queued` flag before it queues the number, and the runtime clears
//!   it before it polls. A wake during a poll therefore queues the task again.
//! - Other threads queue under `Remote`'s lock. The runtime falls asleep under the same lock and
//!   only while that queue is empty, so no wake is lost.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::{Pin, pin};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

/// Polls between 2 looks at `epoll`, so ready tasks cannot starve sockets and timers.
const POLLS_PER_LOOK: usize = 64;
/// Reads and writes a task may do in 1 poll before it lets the others run.
const IO_PER_POLL: u32 = 128;
const THREADS: usize = 4;
const THREAD_STACK: usize = 256 * 1024;
const EVENTS: usize = 32;
const MAIN: Id = Id {
    slot: u32::MAX,
    age: 0,
};
/// The `epoll` token of the `eventfd`.
const WAKE_TOKEN: u64 = u64::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Id {
    slot: u32,
    /// Tells a slot's present holder from earlier ones.
    age: u32,
}

/// Values by `Id`. An `Id` of a removed value finds nothing.
struct Slots<T> {
    slots: Vec<(u32, Option<T>)>,
    free: Vec<u32>,
}

impl<T> Slots<T> {
    const fn new() -> Slots<T> {
        Slots {
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
    fn insert(&mut self, make: impl FnOnce(Id) -> T) -> Id {
        let slot = self.free.pop().unwrap_or_else(|| {
            self.slots.push((0, None));
            self.slots.len() as u32 - 1
        });
        let entry = &mut self.slots[slot as usize];
        let id = Id { slot, age: entry.0 };
        entry.1 = Some(make(id));
        id
    }
    fn get(&mut self, id: Id) -> Option<&mut T> {
        let entry = self.slots.get_mut(id.slot as usize)?;
        if entry.0 == id.age {
            entry.1.as_mut()
        } else {
            None
        }
    }
    fn remove(&mut self, id: Id) -> Option<T> {
        self.get(id)?;
        let entry = &mut self.slots[id.slot as usize];
        entry.0 = entry.0.wrapping_add(1);
        self.free.push(id.slot);
        entry.1.take()
    }
}

struct Runtime {
    epoll: OwnedFd,
    remote: Arc<Remote>,
    ready: RefCell<VecDeque<Id>>,
    /// Tasks that asked to run again after the next look at `epoll`.
    yielded: RefCell<Vec<Waker>>,
    tasks: RefCell<Slots<Task>>,
    sources: RefCell<Slots<Rc<Source>>>,
    /// Latest first.
    timers: RefCell<Vec<Timer>>,
    timer_ids: Cell<u64>,
    signals: RefCell<Vec<Waker>>,
    signals_seen: Cell<u64>,
    io_left: Cell<u32>,
    pool: Arc<Pool>,
}

struct Task {
    /// `None` while it is polled.
    future: Option<Pin<Box<dyn Future<Output = ()>>>>,
    waker: Arc<TaskWaker>,
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Runtime>>> = const { RefCell::new(None) };
}

fn current() -> Rc<Runtime> {
    CURRENT
        .with_borrow(|current| current.clone())
        .expect("inside the runtime")
}

// ----- wakers -----

struct Remote {
    event: OwnedFd,
    queue: Mutex<Queue>,
}

struct Queue {
    ids: Vec<Id>,
    /// The runtime sleeps in `epoll_wait` or is about to.
    asleep: bool,
}

impl Remote {
    fn push(&self, id: Id) {
        let mut queue = self.queue.lock().unwrap();
        queue.ids.push(id);
        let asleep = std::mem::take(&mut queue.asleep);
        // The runtime takes the lock as soon as it wakes.
        drop(queue);
        if asleep {
            write_event(self.event.as_raw_fd());
        }
    }
}

fn write_event(event: RawFd) {
    // SAFETY: writes 8 bytes of a local value. An `eventfd` takes nothing else, and a full one is awake.
    unsafe { libc::write(event, (&raw const ONE).cast(), 8) };
}
static ONE: u64 = 1;

struct TaskWaker {
    id: Id,
    queued: AtomicBool,
    remote: Arc<Remote>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if self.queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let here = CURRENT.try_with(|current| {
            let current = current.try_borrow().ok()?;
            let runtime = current
                .as_ref()
                .filter(|runtime| Arc::ptr_eq(&runtime.remote, &self.remote))?;
            runtime.ready.borrow_mut().push_back(self.id);
            Some(())
        });
        if !matches!(here, Ok(Some(()))) {
            self.remote.push(self.id);
        }
    }
}

// ----- the loop -----

pub fn block_on<T>(main: impl Future<Output = T>) -> T {
    let runtime = Rc::new(Runtime::new().expect("an epoll instance"));
    CURRENT.set(Some(runtime.clone()));
    let mut main = pin!(main);
    let waker = Arc::new(TaskWaker {
        id: MAIN,
        queued: AtomicBool::new(true),
        remote: runtime.remote.clone(),
    });
    runtime.ready.borrow_mut().push_back(MAIN);
    let result = 'run: loop {
        for _ in 0..POLLS_PER_LOOK {
            let Some(id) = runtime.ready.borrow_mut().pop_front() else {
                break;
            };
            runtime.io_left.set(IO_PER_POLL);
            if id == MAIN {
                waker.queued.swap(false, Ordering::AcqRel);
                let task = Waker::from(waker.clone());
                if let Poll::Ready(value) = main.as_mut().poll(&mut Context::from_waker(&task)) {
                    break 'run value;
                }
            } else {
                runtime.poll_task(id);
            }
        }
        runtime.look();
    };
    // Futures may use the runtime while they are dropped.
    let tasks = std::mem::replace(&mut *runtime.tasks.borrow_mut(), Slots::new());
    drop(tasks);
    CURRENT.set(None);
    result
}

impl Runtime {
    fn new() -> io::Result<Runtime> {
        // SAFETY: both calls return a new descriptor or -1.
        let (epoll, event) = unsafe {
            (
                owned(libc::epoll_create1(libc::EPOLL_CLOEXEC))?,
                owned(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK))?,
            )
        };
        control(
            &epoll,
            libc::EPOLL_CTL_ADD,
            event.as_raw_fd(),
            libc::EPOLLIN | libc::EPOLLET,
            WAKE_TOKEN,
        )?;
        SIGNAL_EVENT.store(event.as_raw_fd(), Ordering::Release);
        Ok(Runtime {
            epoll,
            remote: Arc::new(Remote {
                event,
                queue: Mutex::new(Queue {
                    ids: Vec::new(),
                    asleep: false,
                }),
            }),
            ready: RefCell::default(),
            yielded: RefCell::default(),
            tasks: RefCell::new(Slots::new()),
            sources: RefCell::new(Slots::new()),
            timers: RefCell::default(),
            timer_ids: Cell::new(0),
            signals: RefCell::default(),
            signals_seen: Cell::new(0),
            io_left: Cell::new(IO_PER_POLL),
            pool: Arc::default(),
        })
    }

    fn poll_task(&self, id: Id) {
        // Taken out of the table, because the task may spawn or end others.
        let Some((mut future, waker)) = self
            .tasks
            .borrow_mut()
            .get(id)
            .and_then(|task| Some((task.future.take()?, task.waker.clone())))
        else {
            return;
        };
        waker.queued.swap(false, Ordering::AcqRel);
        let done = future
            .as_mut()
            .poll(&mut Context::from_waker(&Waker::from(waker)))
            .is_ready();
        if done {
            self.tasks.borrow_mut().remove(id);
        } else if let Some(task) = self.tasks.borrow_mut().get(id) {
            task.future = Some(future);
        }
    }

    /// Takes what is ready in `epoll`. Sleeps for it when no task can run.
    fn look(&self) {
        let mut wait = -1;
        if !self.ready.borrow().is_empty() || !self.yielded.borrow().is_empty() {
            wait = 0;
        } else if let Some(next) = self.timers.borrow().last() {
            // Rounded up, or the runtime would wake just before the timer and look again.
            let left = next.at.saturating_duration_since(Instant::now());
            wait = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        }
        {
            let mut queue = self.remote.queue.lock().unwrap();
            if !queue.ids.is_empty() {
                wait = 0;
            }
            queue.asleep = wait != 0;
        }
        // SAFETY: the kernel fills at most `EVENTS` entries and returns how many.
        let mut events: [libc::epoll_event; EVENTS] = unsafe { std::mem::zeroed() };
        let found = unsafe {
            libc::epoll_wait(
                self.epoll.as_raw_fd(),
                events.as_mut_ptr(),
                EVENTS as i32,
                wait,
            )
        };
        {
            let mut queue = self.remote.queue.lock().unwrap();
            queue.asleep = false;
            self.ready.borrow_mut().extend(queue.ids.drain(..));
        }
        for event in &events[..found.max(0) as usize] {
            let token = event.u64;
            if token == WAKE_TOKEN {
                continue;
            }
            let source = self
                .sources
                .borrow_mut()
                .get(Id {
                    slot: token as u32,
                    age: (token >> 32) as u32,
                })
                .cloned();
            if let Some(source) = source {
                source.ready(event.events as i32);
            }
        }
        let signals = SIGNALS.load(Ordering::Acquire);
        if signals != self.signals_seen.replace(signals) {
            self.signals.take().into_iter().for_each(Waker::wake);
        }
        self.yielded.take().into_iter().for_each(Waker::wake);
        self.fire();
    }

    fn fire(&self) {
        if self.timers.borrow().is_empty() {
            return;
        }
        let now = Instant::now();
        loop {
            let due = self.timers.borrow_mut().pop_if(|timer| timer.at <= now);
            let Some(timer) = due else { return };
            timer.waker.wake();
        }
    }
}

pub fn spawn(task: impl Future<Output = ()> + 'static) {
    let runtime = current();
    let id = runtime.tasks.borrow_mut().insert(|id| Task {
        future: Some(Box::pin(task)),
        waker: Arc::new(TaskWaker {
            id,
            queued: AtomicBool::new(true),
            remote: runtime.remote.clone(),
        }),
    });
    runtime.ready.borrow_mut().push_back(id);
}

/// Lets every other ready task, socket and timer go first.
pub async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        current().yielded.borrow_mut().push(cx.waker().clone());
        Poll::Pending
    })
    .await
}

// ----- timers -----

struct Timer {
    at: Instant,
    id: u64,
    waker: Waker,
}

/// Ready at its time. Dropping it takes it off the list.
struct Sleep {
    at: Instant,
    id: Option<u64>,
}

impl Sleep {
    fn place(&self, timers: &[Timer], id: u64) -> Result<usize, usize> {
        timers.binary_search_by(|timer| (self.at, id).cmp(&(timer.at, timer.id)))
    }
}

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let runtime = current();
        let mut timers = runtime.timers.borrow_mut();
        if let Some(id) = self.id {
            // A timer that is gone has fired.
            let Ok(place) = self.place(&timers, id) else {
                self.id = None;
                return Poll::Ready(());
            };
            timers[place].waker.clone_from(cx.waker());
            return Poll::Pending;
        }
        if self.at <= Instant::now() {
            return Poll::Ready(());
        }
        let id = runtime.timer_ids.get() + 1;
        runtime.timer_ids.set(id);
        let place = self.place(&timers, id).unwrap_or_else(|place| place);
        timers.insert(
            place,
            Timer {
                at: self.at,
                id,
                waker: cx.waker().clone(),
            },
        );
        self.id = Some(id);
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let runtime = CURRENT.with_borrow(|current| current.clone());
        if let Some(runtime) = runtime {
            let mut timers = runtime.timers.borrow_mut();
            if let Ok(place) = self.place(&timers, id) {
                timers.remove(place);
            }
        }
    }
}

pub async fn sleep(wait: Duration) {
    Sleep {
        at: Instant::now() + wait,
        id: None,
    }
    .await
}

pub async fn timeout_at<T>(at: Instant, work: impl Future<Output = T>) -> Option<T> {
    let mut work = pin!(work);
    let mut sleep = Sleep { at, id: None };
    poll_fn(|cx| match work.as_mut().poll(cx) {
        Poll::Ready(value) => Poll::Ready(Some(value)),
        Poll::Pending => Pin::new(&mut sleep).poll(cx).map(|()| None),
    })
    .await
}

// ----- sockets, pipes and children -----

/// A descriptor `epoll` watches. It reports each change once, so `readable` stays true until a read finds nothing.
struct Source {
    fd: RawFd,
    id: Cell<Id>,
    readable: Cell<bool>,
    writable: Cell<bool>,
    /// The other side closed. That is reported once, maybe together with the last bytes, so from then
    /// on only a read or write that finds nothing says so.
    ended: Cell<bool>,
    reader: Cell<Option<Waker>>,
    writer: Cell<Option<Waker>>,
}

impl Source {
    fn ready(&self, events: i32) {
        let ended = libc::EPOLLHUP | libc::EPOLLERR;
        if events & (libc::EPOLLRDHUP | ended) != 0 {
            self.ended.set(true);
        }
        if events & (libc::EPOLLIN | libc::EPOLLRDHUP | ended) != 0 {
            self.readable.set(true);
            self.reader.take().into_iter().for_each(Waker::wake);
        }
        if events & (libc::EPOLLOUT | ended) != 0 {
            self.writable.set(true);
            self.writer.take().into_iter().for_each(Waker::wake);
        }
    }
}

/// Takes the source off `epoll` when dropped. Must be dropped before its descriptor closes.
struct Watch(Rc<Source>);

impl Watch {
    fn new(fd: RawFd, interest: i32) -> io::Result<Watch> {
        let runtime = current();
        let mut source = None;
        let id = runtime.sources.borrow_mut().insert(|id| {
            let new = Rc::new(Source {
                fd,
                id: Cell::new(id),
                readable: Cell::new(false),
                writable: Cell::new(false),
                ended: Cell::new(false),
                reader: Cell::default(),
                writer: Cell::default(),
            });
            source = Some(new.clone());
            new
        });
        let watch = Watch(source.expect("insert made it"));
        control(
            &runtime.epoll,
            libc::EPOLL_CTL_ADD,
            fd,
            interest | libc::EPOLLET,
            u64::from(id.age) << 32 | u64::from(id.slot),
        )?;
        Ok(watch)
    }

    /// Runs `work` once the descriptor is ready, and again when it finds nothing there. `whole` says
    /// that the result left nothing behind, which saves the call that would find that out.
    fn poll<T>(
        &self,
        cx: &mut Context<'_>,
        read: bool,
        mut work: impl FnMut() -> io::Result<T>,
        whole: impl Fn(&T) -> bool,
    ) -> Poll<io::Result<T>> {
        let runtime = current();
        let (ready, waiter) = if read {
            (&self.0.readable, &self.0.reader)
        } else {
            (&self.0.writable, &self.0.writer)
        };
        let left = runtime.io_left.get();
        if left == 0 {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        while ready.get() {
            match work() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => ready.set(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Poll::Ready(Err(error)),
                Ok(done) => {
                    runtime.io_left.set(left - 1);
                    if whole(&done) && !self.0.ended.get() {
                        ready.set(false);
                    }
                    return Poll::Ready(Ok(done));
                }
            }
        }
        waiter.set(Some(cx.waker().clone()));
        Poll::Pending
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let runtime = CURRENT.with_borrow(|current| current.clone());
        if let Some(runtime) = runtime {
            let _ = control(&runtime.epoll, libc::EPOLL_CTL_DEL, self.0.fd, 0, 0);
            runtime.sources.borrow_mut().remove(self.0.id.get());
        }
    }
}

fn control(epoll: &OwnedFd, what: i32, fd: RawFd, events: i32, token: u64) -> io::Result<()> {
    let mut event = libc::epoll_event {
        events: events as u32,
        u64: token,
    };
    // SAFETY: the kernel only reads `event`.
    check(unsafe { libc::epoll_ctl(epoll.as_raw_fd(), what, fd, &mut event) }).map(drop)
}

fn check(result: i32) -> io::Result<i32> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// # Safety
/// `fd` must be a new descriptor nobody else owns, or negative after a failed call.
unsafe fn owned(fd: i32) -> io::Result<OwnedFd> {
    check(fd).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
}

pub struct TcpStream {
    watch: Watch,
    stream: std::net::TcpStream,
}

impl TcpStream {
    pub async fn connect(to: SocketAddr) -> io::Result<TcpStream> {
        let SocketAddr::V4(v4) = to else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        // SAFETY: a new socket, and an address that lives through the call.
        let stream = unsafe {
            let fd = owned(libc::socket(
                libc::AF_INET,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            ))?;
            let address = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*v4.ip()).to_be(),
                },
                sin_zero: [0; 8],
            };
            let begun = check(libc::connect(
                fd.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as u32,
            ));
            if let Err(error) = begun
                && error.raw_os_error() != Some(libc::EINPROGRESS)
            {
                return Err(error);
            }
            std::net::TcpStream::from(fd)
        };
        let watch = Watch::new(
            stream.as_raw_fd(),
            libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP,
        )?;
        poll_fn(|cx| watch.poll(cx, false, || Ok(()), |()| false)).await?;
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
        stream.set_nodelay(true)?;
        Ok(TcpStream { watch, stream })
    }
    pub fn poll_read(&mut self, cx: &mut Context<'_>, into: &mut [u8]) -> Poll<io::Result<usize>> {
        let size = into.len();
        self.watch.poll(
            cx,
            true,
            || (&self.stream).read(into),
            |read| *read > 0 && *read < size,
        )
    }
    pub fn poll_write(&mut self, cx: &mut Context<'_>, from: &[u8]) -> Poll<io::Result<usize>> {
        self.watch.poll(
            cx,
            false,
            || (&self.stream).write(from),
            |written| *written < from.len(),
        )
    }
}

/// A descriptor another process shares, read only when it is ready, so it needs no `O_NONBLOCK`.
pub struct Pipe {
    watch: Watch,
    fd: RawFd,
}

impl Pipe {
    pub fn new(fd: RawFd) -> io::Result<Pipe> {
        Ok(Pipe {
            watch: Watch::new(fd, libc::EPOLLIN)?,
            fd,
        })
    }
    pub async fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let size = into.len();
        poll_fn(|cx| {
            self.watch.poll(
                cx,
                true,
                || super::read_fd(self.fd, into),
                |read| *read > 0 && *read < size,
            )
        })
        .await
    }
}

/// Runs `command` to its end and returns what it wrote to stdout.
pub async fn output(mut command: std::process::Command) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut child = command.spawn()?;
    let pipe = child.stdout.take().expect("a piped stdout");
    let mut reader = Pipe::new(pipe.as_raw_fd())?;
    let (mut out, mut buf) = (Vec::new(), [0; 8192]);
    loop {
        match reader.read(&mut buf).await? {
            0 => break,
            read => out.extend_from_slice(&buf[..read]),
        }
    }
    drop(reader);
    exited(child.id()).await?;
    Ok((child.wait()?, out))
}

/// Waits until child `pid` exited and leaves it unreaped.
async fn exited(pid: u32) -> io::Result<()> {
    // SAFETY: returns a new descriptor. The child is unreaped, so `pid` is still its own.
    let pidfd =
        unsafe { owned(libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) as i32)? };
    let watch = Watch::new(pidfd.as_raw_fd(), libc::EPOLLIN)?;
    poll_fn(|cx| watch.poll(cx, true, || Ok(()), |()| false)).await
}

// ----- signals -----

static SIGNAL_EVENT: AtomicI32 = AtomicI32::new(-1);
/// Signals caught so far.
static SIGNALS: AtomicU64 = AtomicU64::new(0);

/// A handler and not a `signalfd`: a `signalfd` needs the signal blocked, and children would inherit that.
extern "C" fn caught(_: i32) {
    SIGNALS.fetch_add(1, Ordering::AcqRel);
    write_event(SIGNAL_EVENT.load(Ordering::Acquire));
}

pub struct Signal {
    seen: u64,
}

/// The study listens to 1 signal. cielR would count each number on its own.
pub fn signal(number: i32) -> io::Result<Signal> {
    // SAFETY: `caught` only touches atomics and calls `write`.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = caught as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        check(libc::sigaction(number, &action, std::ptr::null_mut()))?;
    }
    Ok(Signal {
        seen: SIGNALS.load(Ordering::Acquire),
    })
}

impl Signal {
    pub async fn recv(&mut self) {
        poll_fn(|cx| {
            let now = SIGNALS.load(Ordering::Acquire);
            if std::mem::replace(&mut self.seen, now) != now {
                return Poll::Ready(());
            }
            current().signals.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

// ----- helper threads -----

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pool {
    state: Mutex<PoolState>,
    work: Condvar,
}

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    threads: usize,
    idle: usize,
}

pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, result) = oneshot::channel();
    let pool = current().pool.clone();
    pool.run(Box::new(move || drop(sender.send(work()))));
    result.await.expect("the job sends its result")
}

impl Pool {
    fn run(self: &Arc<Self>, job: Job) {
        let mut state = self.state.lock().unwrap();
        state.jobs.push_back(job);
        if state.idle >= state.jobs.len() {
            drop(state);
            self.work.notify_one();
        } else if state.threads < THREADS {
            let pool = self.clone();
            let started = std::thread::Builder::new()
                .stack_size(THREAD_STACK)
                .spawn(move || pool.serve());
            match started {
                Ok(_) => state.threads += 1,
                // A thread that runs takes the job later.
                Err(_) if state.threads > 0 => {}
                Err(error) => panic!("no helper thread: {error}"),
            }
        }
    }

    fn serve(&self) {
        let mut state = self.state.lock().unwrap();
        loop {
            while let Some(job) = state.jobs.pop_front() {
                drop(state);
                job();
                state = self.state.lock().unwrap();
            }
            state.idle += 1;
            let (woken, waited) = self
                .work
                .wait_timeout(state, Duration::from_millis(super::KEEP_MS))
                .unwrap();
            state = woken;
            state.idle -= 1;
            if waited.timed_out() && state.jobs.is_empty() {
                state.threads -= 1;
                return;
            }
        }
    }
}
