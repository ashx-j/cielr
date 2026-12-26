use regex_automata::meta::{Config, Regex};
use regex_automata::util::syntax;
use std::time::Instant;
use std::hint::black_box;
fn main() {
    let text = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    let mut odd = Vec::new();
    for line in text.split(|b| *b == b'\n') { odd.extend_from_slice("é ".as_bytes()); odd.extend_from_slice(line); odd.push(b'\n'); }
    for pattern in ["(a|b)", "(foo|bar)[^z]*fn", r"(pub|fn)\s+(\w+)", r"^(use|pub)\b", r"\bfn\b", r"^\s*(pub )?fn (\w+)\b"] {
        for onepass in [true, false] {
            let make = || Regex::builder()
                .configure(Config::new().nfa_size_limit(Some(10 << 20)).hybrid_cache_capacity(2 << 20).utf8_empty(false).onepass(onepass))
                .syntax(syntax::Config::new().utf8(false).multi_line(true))
                .build(pattern).unwrap();
            let median = |mut f: Box<dyn FnMut()>, n| { let mut t: Vec<_> = (0..n).map(|_| { let s = Instant::now(); f(); s.elapsed().as_nanos() }).collect(); t.sort(); t[n/2] as f64 / 1000.0 };
            let build = median(Box::new(|| drop(black_box(make()))), 501);
            let mut found = [0; 2];
            let mut run = |text: &[u8], at: usize| { let r = make(); let t = Instant::now(); let mut n = 0; for l in text.split(|b| *b == b'\n') { n += r.is_match(l) as usize } found[at] = n; t.elapsed().as_nanos() as f64 / 1000.0 };
            let mut plain: Vec<f64> = (0..21).map(|_| run(&text, 0)).collect(); plain.sort_by(f64::total_cmp);
            let mut other: Vec<f64> = (0..21).map(|_| run(&odd, 1)).collect(); other.sort_by(f64::total_cmp);
            println!("{pattern:26} onepass={onepass:5} build {build:8.1} us  lines {:9.1} us  non-ASCII lines {:9.1} us {found:?}", plain[10], other[10]);
        }
    }
}
