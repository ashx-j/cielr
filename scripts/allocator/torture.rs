// torture <seconds> <threads> <busy percent>: allocates, grows, shrinks and frees on many threads, also blocks another
// thread made, and checks every block's content before it goes.
use std::{sync::mpsc, thread, time::{Duration, Instant}};
fn main() {
    let a: Vec<u64> = std::env::args().skip(1).map(|a| a.parse().unwrap()).collect();
    let end = Instant::now() + Duration::from_secs(a[0]);
    let (txs, rxs): (Vec<_>, Vec<_>) = (0..a[1]).map(|_| mpsc::sync_channel::<(u8, Vec<u8>)>(64)).unzip();
    let total: u64 = thread::scope(|s| {
        let hs: Vec<_> = rxs.into_iter().enumerate().map(|(n, rx)| { let txs = txs.clone(); let busy = a[2]; s.spawn(move || {
            let mut x = 0x9E3779B97F4A7C15u64.wrapping_mul(n as u64 + 1); let mut ops = 0u64;
            let mut next = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
            let mut held: Vec<(u8, Vec<u8>)> = Vec::new();
            let check = |b: &(u8, Vec<u8>)| assert!(b.1.iter().all(|v| *v == b.0), "damaged block");
            while Instant::now() < end {
                let t = Instant::now();
                for _ in 0..2000 { ops += 1; let r = next();
                    let size = match r % 100 { 0..60 => r >> 8 & 0xff, 60..90 => r >> 8 & 0x1fff, 90..99 => r >> 8 & 0xffff, _ => r >> 8 & 0x7ffff } as usize;
                    match next() % 8 {
                        0..3 => { let tag = next() as u8; held.push((tag, vec![tag; size])) }
                        3 if !held.is_empty() => { let i = next() as usize % held.len(); let b = &mut held[i]; check(b); b.1.resize(size, b.0); b.1.shrink_to_fit(); }
                        4 if !held.is_empty() => { let i = next() as usize % held.len(); let b = held.swap_remove(i); if let Err(e) = txs[next() as usize % txs.len()].try_send(b) { let (mpsc::TrySendError::Full(b) | mpsc::TrySendError::Disconnected(b)) = e; check(&b); } }
                        5 => while let Ok(b) = rx.try_recv() { check(&b) },
                        _ if held.len() > 400 || next() % 2 == 0 => if !held.is_empty() { let i = next() as usize % held.len(); check(&held.swap_remove(i)); },
                        _ => {}
                    }
                    if ops % 200_000 == 0 { held.iter().for_each(check); held.clear(); thread::spawn(|| drop(vec![1u8; 100_000])).join().unwrap(); }
                }
                thread::sleep(t.elapsed() * (100 - busy) as u32 / busy as u32);
            }
            ops })}).collect();
        hs.into_iter().map(|h| h.join().unwrap()).sum()
    });
    println!("{total} operations, no damaged block");
}
