//! What 1 trip to the thread pool and back costs on this machine, without root. `rustc -O --target x86_64-unknown-linux-musl wakes.rs`
//!
//! It copies the shape of a tool call: a wait of 10 ms for the model, then 7 trips in a row. For each trip the main thread wakes
//! a pool thread that sleeps on a futex, that thread works for 60 us and wakes the main thread, which sleeps on a pipe.
//! `taskset -c 1 ./wakes` shows the same on a single CPU.
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn work(time: Duration) {
    let start = Instant::now();
    while start.elapsed() < time {}
}

fn main() {
    const TRIPS: usize = 7;
    let rounds = std::env::args().nth(1).map_or(1000, |n| n.parse().unwrap());
    let (mut near, mut far) = UnixStream::pair().unwrap();
    let task = Arc::new((Mutex::new(None::<Instant>), Condvar::new()));
    let (theirs, waits) = (task.clone(), Arc::new(Mutex::new((Duration::ZERO, Instant::now()))));
    let told = waits.clone();
    std::thread::spawn(move || {
        loop {
            let mut slot = theirs.0.lock().unwrap();
            let sent = loop {
                match slot.take() {
                    Some(sent) => break sent,
                    None => slot = theirs.1.wait(slot).unwrap(),
                }
            };
            drop(slot);
            let out = sent.elapsed();
            work(Duration::from_micros(60));
            *told.lock().unwrap() = (out, Instant::now());
            far.write_all(&[1]).unwrap();
        }
    });
    let mut all = vec![(vec![], vec![]); TRIPS];
    for _ in 0..rounds {
        std::thread::sleep(Duration::from_millis(10));
        for (out, back) in &mut all {
            *task.0.lock().unwrap() = Some(Instant::now());
            task.1.notify_one();
            near.read_exact(&mut [0]).unwrap();
            let (wait, sent) = *waits.lock().unwrap();
            back.push(sent.elapsed().as_nanos() as f64 / 1e3);
            out.push(wait.as_nanos() as f64 / 1e3);
            work(Duration::from_micros(20));
        }
    }
    println!("trip | to the pool, us: median, 9 of 10 below | back, us: median, 9 of 10 below");
    for (n, (out, back)) in all.iter_mut().enumerate() {
        out.sort_by(f64::total_cmp);
        back.sort_by(f64::total_cmp);
        let at = |v: &[f64], part: usize| v[v.len() * part / 10];
        println!("{} | {:.0}, {:.0} | {:.0}, {:.0}", n + 1, at(out, 5), at(out, 9), at(back, 5), at(back, 9));
    }
}
