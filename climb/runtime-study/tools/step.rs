//! step <out> <command...>: runs a command instruction by instruction and counts each address, all threads.
//! On SIGUSR1 it writes `<out>.<n>` with `address count` lines, a `threads` line, and starts counting again. Also at the end.
//! Build: agent-build rustc -O --target x86_64-unknown-linux-musl tools/step.rs (with the libc crate), see build.sh.
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static DUMP: AtomicBool = AtomicBool::new(false);
extern "C" fn dump(_: i32) {
    DUMP.store(true, Ordering::Relaxed);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let argv: Vec<CString> = args[1..]
        .iter()
        .map(|a| CString::new(a.as_str()).unwrap())
        .collect();
    let mut ptrs: Vec<_> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe {
        let child = libc::fork();
        if child == 0 {
            libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
            libc::execv(ptrs[0], ptrs.as_ptr());
            libc::_exit(127);
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = dump as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut());
        let mut status = 0;
        libc::waitpid(child, &mut status, 0);
        libc::ptrace(
            libc::PTRACE_SETOPTIONS,
            child,
            0,
            libc::PTRACE_O_TRACECLONE | libc::PTRACE_O_EXITKILL,
        );
        std::fs::write(format!("{}.pid", args[0]), child.to_string()).unwrap();
        let mut counts: HashMap<u64, u64> = HashMap::new();
        let mut new: HashSet<i32> = HashSet::new();
        let (mut part, mut threads, mut steps) = (0, 0, 0u64);
        libc::ptrace(libc::PTRACE_SINGLESTEP, child, 0, 0);
        let mut code = 0;
        loop {
            if DUMP.swap(false, Ordering::Relaxed) {
                write(&args[0], part, &mut counts, &mut threads, &mut steps);
                part += 1;
            }
            let tid = libc::waitpid(-1, &mut status, libc::__WALL);
            if tid < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                if tid == child {
                    code = libc::WEXITSTATUS(status);
                }
                continue;
            }
            let (signal, event) = (libc::WSTOPSIG(status), status >> 16);
            let mut pass = 0;
            if event == libc::PTRACE_EVENT_CLONE {
                threads += 1;
            } else if signal == libc::SIGTRAP {
                // Offset of `rip` in `struct user`.
                let rip = libc::ptrace(libc::PTRACE_PEEKUSER, tid, 16 * 8, 0) as u64;
                *counts.entry(rip).or_default() += 1;
                steps += 1;
            } else if signal == libc::SIGSTOP && new.insert(tid) {
                // A new thread's first stop.
            } else {
                pass = signal;
            }
            libc::ptrace(libc::PTRACE_SINGLESTEP, tid, 0, pass);
        }
        write(&args[0], part, &mut counts, &mut threads, &mut steps);
        std::process::exit(code);
    }
}

fn write(out: &str, part: u32, counts: &mut HashMap<u64, u64>, threads: &mut u32, steps: &mut u64) {
    let mut file =
        std::io::BufWriter::new(std::fs::File::create(format!("{out}.{part}.tmp")).unwrap());
    writeln!(file, "threads {threads} steps {steps}").unwrap();
    for (address, count) in counts.drain() {
        writeln!(file, "{address:x} {count}").unwrap();
    }
    file.into_inner().unwrap();
    std::fs::rename(format!("{out}.{part}.tmp"), format!("{out}.{part}")).unwrap();
    (*threads, *steps) = (0, 0);
}
