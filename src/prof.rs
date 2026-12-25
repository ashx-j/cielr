//! Lab only: samples the stack each ms of CPU time.
use std::sync::atomic::{AtomicUsize, Ordering};
const WORDS: usize = 8 << 20;
static mut BUF: [usize; WORDS] = [0; WORDS];
static AT: AtomicUsize = AtomicUsize::new(0);
unsafe extern "C" fn hit(_: i32, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    unsafe {
        let g = &(*(ctx as *mut libc::ucontext_t)).uc_mcontext.gregs;
        let (rip, mut bp, sp) = (g[16] as usize, g[10] as usize, g[15] as usize);
        let mut stack = [0usize; 64];
        let mut now: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
        // The first word of a sample is its time, in ns.
        stack[0] = (now.tv_sec as usize) * 1_000_000_000 + now.tv_nsec as usize;
        stack[1] = rip;
        let mut n = 2;
        let mut low = sp;
        while n < 63 && bp >= low && bp < sp + (1 << 20) && bp % 8 == 0 {
            let ret = *((bp + 8) as *const usize);
            if ret < 0x1000 { break; }
            stack[n] = ret;
            n += 1;
            low = bp + 16;
            bp = *(bp as *const usize);
        }
        let at = AT.fetch_add(n + 1, Ordering::Relaxed);
        if at + n + 1 < WORDS {
            let base = &raw mut BUF as *mut usize;
            for i in 0..n { *base.add(at + 1 + i) = stack[i]; }
            *base.add(at) = n;
        }
    }
}
pub fn start() {
    if std::env::var_os("CIELR_PROF").is_none() { return; }
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = hit as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
        libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
        let t = libc::itimerval { it_interval: libc::timeval { tv_sec: 0, tv_usec: 1000 }, it_value: libc::timeval { tv_sec: 0, tv_usec: 1000 } };
        libc::setitimer(libc::ITIMER_PROF, &t, std::ptr::null_mut());
    }
}
pub fn stop() {
    let Some(path) = std::env::var_os("CIELR_PROF") else { return };
    unsafe {
        let t: libc::itimerval = std::mem::zeroed();
        libc::setitimer(libc::ITIMER_PROF, &t, std::ptr::null_mut());
        let base = &raw const BUF as *const usize;
        let mut out = String::new();
        let mut at = 0;
        while at < AT.load(Ordering::Relaxed).min(WORDS - 70) {
            let n = *base.add(at);
            for i in 0..n { out.push_str(&format!("{:x} ", *base.add(at + 1 + i))); }
            out.push('\n');
            at += n + 1;
        }
        let path = format!("{}.{}", path.to_string_lossy(), std::process::id());
        let _ = std::fs::write(path, out);
    }
}
