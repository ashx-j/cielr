//! A server that keeps what it gets byte for byte, for tests of what cielR sends.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

/// Answers every request with `400` and `{}`.
pub struct Recorder {
    pub url: String,
    requests: mpsc::Receiver<String>,
}

impl Recorder {
    pub fn start() -> Recorder {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let url = format!("http://{address}");
        let (seen, requests) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, seen, address) = (stream.unwrap(), seen.clone(), address.clone());
                thread::spawn(move || {
                    let mut got = Vec::new();
                    let mut byte = [0];
                    while stream.read(&mut byte).is_ok_and(|read| read == 1) {
                        got.push(byte[0]);
                        if is_whole(&got) {
                            let request = String::from_utf8(std::mem::take(&mut got)).unwrap();
                            let _ = seen.send(request.replace(&address, "ADDR"));
                            let answer = b"HTTP/1.1 400 Bad\r\ncontent-length: 2\r\n\r\n{}";
                            stream.write_all(answer).unwrap();
                        }
                    }
                });
            }
        });
        Recorder { url, requests }
    }

    /// The next request, its line ends as `\n`.
    pub fn next(&self) -> String {
        let request = self.requests.try_recv().expect("a request was answered");
        request.replace("\r\n", "\n")
    }
}

fn is_whole(request: &[u8]) -> bool {
    let text = String::from_utf8_lossy(request);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    if head.contains("transfer-encoding: chunked") {
        return body.ends_with("0\r\n\r\n");
    }
    let length = head.split("content-length: ").nth(1);
    length.is_none_or(|rest| {
        let length = rest.lines().next().unwrap();
        body.len() == length.parse::<usize>().unwrap()
    })
}
