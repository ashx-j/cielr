//! Lab only: runs tool calls with the old and the new tools and compares them.
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

fn cpu() -> u64 {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
fn anon(key: &str) -> u64 {
    let t = std::fs::read_to_string("/proc/self/status").unwrap();
    t.lines().find(|l| l.starts_with(key)).unwrap().split_whitespace().nth(1).unwrap().parse().unwrap()
}

macro_rules! side {
    ($name:ident, $tools:ident) => {
        async fn $name(tool: &str, args: &str, cwd: &Path, out: &Path) -> String {
            use crate::$tools::*;
            let ctx = ToolContext {
                cwd: cwd.to_owned(),
                output_dir: out.to_owned(),
                commands: background::Commands::default(),
                parent_output_dirs: vec![out.with_file_name("parent.out")],
            };
            let input = Input::parse(find(tool), args);
            let o = run(input, "call_1", &ctx, &CancelSignal::default()).await;
            LAST.with(|l| l.set(cpu()));
            let raw = o.raw_output.map(|v| v.to_string());
            let diff = o.diff.map(|d| (d.path, d.old_text, d.new_text));
            format!("{:?}|{}|{diff:?}|{raw:?}", o.content, o.is_error)
        }
    };
}
thread_local!(static LAST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
side!(old, tools_old);
side!(new, tools);

/// climb <both|old|new> <repeat> <dir a> <dir b> < calls: a line is `tool<TAB>json`.
pub fn main(args: &[&str]) {
    let (mode, repeat) = (args[0], args[1].parse::<usize>().unwrap());
    let (a, b) = (PathBuf::from(args[2]), PathBuf::from(args[3]));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(crate::limits::BLOCKING_THREADS).build().unwrap();
    let mut times: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let (mut bad, mut n, mut errors) = (0, 0, 0);
    let before = (anon("RssAnon"), anon("VmHWM"));
    runtime.block_on(async {
        for (at, line) in std::io::stdin().lock().lines().enumerate() {
            let line = line.unwrap();
            let (tool, json) = line.split_once('\t').unwrap();
            let (mut best_old, mut best_new) = (u64::MAX, u64::MAX);
            let (mut was, mut is) = (String::new(), String::new());
            for turn in 0..repeat {
                for side in [(at + turn) % 2, (at + turn + 1) % 2] {
                    if mode == "both" {
                        unsafe { std::env::set_var("CIELR_HOME", [&a, &b][side].join("home")) };
                    }
                    let start = cpu();
                    if side == 0 && mode != "new" {
                        was = old(tool, json, &a.join("work"), &a.join("s/x.out")).await;
                        best_old = best_old.min(LAST.with(|l| l.get()) - start);
                    } else if side == 1 && mode != "old" {
                        is = new(tool, json, &b.join("work"), &b.join("s/x.out")).await;
                        best_new = best_new.min(LAST.with(|l| l.get()) - start);
                    }
                }
            }
            n += 1;
            errors += usize::from(was.contains("|true|"));
            if mode == "both" {
                let is = is.replace(b.to_str().unwrap(), a.to_str().unwrap());
                if was != is {
                    bad += 1;
                    if bad <= 12 {
                        let same = was.bytes().zip(is.bytes()).take_while(|(a, b)| a == b).count();
                        let from = was.floor_char_boundary(same.saturating_sub(150));
                        println!("DIFFERS {line:.400} at {same} of {} and {}\n old {:.300}\n new {:.300}", was.len(), is.len(), &was[from..], &is[from..]);
                    }
                }
            }
            times.entry(tool.to_owned()).or_default().push((best_old, best_new));
        }
    });
    println!("calls {n}, failed calls {errors}, different {bad}");
    println!("anon {} -> {} KiB, peak {} -> {} KiB", before.0, anon("RssAnon"), before.1, anon("VmHWM"));
    for (tool, times) in times {
        let sum = |f: fn(&(u64, u64)) -> u64| times.iter().map(|t| f(t) as f64).sum::<f64>() / times.len() as f64 / 1000.0;
        println!("{tool:6} {:5} calls, us of CPU each: old {:8.1} new {:8.1}", times.len(), sum(|t| t.0), sum(|t| t.1));
    }
}
