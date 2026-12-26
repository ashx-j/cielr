use std::{hint::black_box, time::Instant, collections::HashSet};
fn time(name: &str, bytes: usize, n: usize, mut f: impl FnMut() -> u64) {
    let mut t: Vec<_> = (0..n).map(|_| { let s = Instant::now(); black_box(f()); s.elapsed().as_nanos() }).collect();
    t.sort(); println!("  {name:34} {:9.2} us, {:6.3} ns/byte", t[n / 2] as f64 / 1e3, t[n / 2] as f64 / bytes as f64);
}
fn line_hash(line: &[u8]) -> u64 {
    let d = ring::digest::digest(&ring::digest::SHA256, line);
    u64::from_le_bytes(*d.as_ref().split_first_chunk().unwrap().0)
}
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut start = 0;
    memchr::memchr_iter(b'\n', text).map(move |end| { let l = &text[start..end]; start = end + 1; l })
}
fn starts_with(bytes: &[u8], start: &[u8]) -> bool {
    let Some(bytes) = bytes.get(..start.len()) else { return false };
    let ((bytes, be), (start, se)) = (bytes.as_chunks::<16>(), start.as_chunks());
    bytes.iter().zip(start).all(|(a, b)| a == b) && be == se
}
fn main() {
    event::bench();
    for path in std::env::args().skip(1) {
        let text = std::fs::read(&path).unwrap();
        let count = lines(&text).count();
        let empty = lines(&text).filter(|l| l.is_empty()).count();
        let long = lines(&text).map(|l| (l.len() + 9).div_ceil(64)).sum::<usize>();
        let distinct = lines(&text).collect::<HashSet<_>>().len();
        println!("{} {} bytes, {count} lines, {empty} empty, {distinct} distinct, {long} blocks", path.rsplit('/').next().unwrap(), text.len());
        let flat = text.repeat(1);
        time("hash of each line", text.len(), 301, || lines(&text).map(line_hash).fold(0, |a, b| a ^ b));
        let none = line_hash(b"");
        time("same, but not of empty ones", text.len(), 301, || lines(&text).map(|l| if l.is_empty() { none } else { line_hash(l) }).fold(0, |a, b| a ^ b));
        let mut padded = vec![0u8; 64 * long]; let mut at = 0;
        for l in lines(&text) { padded[at..at + l.len()].copy_from_slice(l); at += 64 * (l.len() + 9).div_ceil(64); }
        time("the blocks alone, as 1 text", text.len(), 301, || line_hash(&padded));
        let copy = black_box(flat.clone());
        time("starts_with of std", text.len(), 301, || black_box(&copy[..]).starts_with(black_box(&text)) as u64);
        time("starts_with in chunks", text.len(), 301, || starts_with(black_box(&copy), black_box(&text)) as u64);
        time("from_utf8_lossy", text.len(), 301, || String::from_utf8_lossy(black_box(&text)).len() as u64);
        time("from_utf8", text.len(), 301, || str::from_utf8(black_box(&text)).unwrap().len() as u64);
    }
}
mod event {
    use serde::Deserialize; use serde_json::value::RawValue; use std::borrow::Cow;
    #[derive(Deserialize)] pub struct Event<'a, R> { #[serde(rename = "type", borrow)] pub kind: Cow<'a, str>, #[serde(default, borrow)] pub delta: Option<Cow<'a, str>>, #[serde(default, borrow)] pub item: Option<&'a RawValue>, pub response: Option<R> }
    #[derive(Deserialize)] pub struct Response<'a> { #[serde(default, borrow)] pub status: Option<Cow<'a, str>>, #[serde(default)] pub usage: Option<Usage> }
    #[derive(Deserialize)] pub struct Usage { #[serde(default)] pub input_tokens: Option<u64>, #[serde(default)] pub output_tokens: Option<u64> }
    pub fn bench() {
        for tools in [10, 40] {
            let tool = r#"{"type":"function","name":"edit","description":"Edits a file.\nIt replaces \"oldText\" with \"newText\". "#.to_owned() + &"It says when to call it and what it returns. ".repeat(20) + r#"","parameters":{"type":"object","properties":{"path":{"type":"string"},"edits":{"type":"array","items":{"type":"object"}}}}}"#;
            let json = format!(r#"{{"type":"response.completed","response":{{"id":"r1","tools":[{}],"status":"completed","usage":{{"input_tokens":5,"output_tokens":7}}}}}}"#, vec![tool; tools].join(","));
            println!("response.completed of {} bytes", json.len());
            super::time("raw, then its fields", json.len(), 1001, || { let e: Event<&RawValue> = serde_json::from_str(&json).unwrap(); let r: Response = serde_json::from_str(e.response.unwrap().get()).unwrap(); r.usage.unwrap().input_tokens.unwrap() });
            super::time("at once", json.len(), 1001, || { let e: Event<Response> = serde_json::from_str(&json).unwrap(); e.response.unwrap().usage.unwrap().input_tokens.unwrap() });
        }
    }
}
