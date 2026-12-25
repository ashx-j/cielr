//! For `climb/ws-live.py`, which tries the WebSocket on the real plan with a few requests. The folder
//! that `CIELR_LIVE` names holds `count`, with the requests so far and the most there may be, and gets
//! a line in `log` for each request: counts, sizes and times, and never a text of the thread.

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;

use super::responses::Finished;
use super::{ModelError, limits};
use crate::identity::{LIVE_COMPARE_ENV, LIVE_ENV};

static FOLDER: LazyLock<Option<PathBuf>> = LazyLock::new(|| env::var_os(LIVE_ENV).map(Into::into));

/// The bytes of the body of the request that goes out.
static SENT: AtomicUsize = AtomicUsize::new(0);

pub fn is_on() -> bool {
    FOLDER.is_some()
}

/// Whether each request over the socket goes out a second time, whole and over HTTP.
pub fn compares() -> bool {
    is_on() && env::var_os(LIVE_COMPARE_ENV).is_some()
}

pub fn sends(bytes: usize) {
    SENT.fetch_add(bytes, Ordering::Relaxed);
}

/// Counts 1 more request or handshake before its first byte goes out, or says why it must not.
pub fn count() -> io::Result<()> {
    let Some(folder) = &*FOLDER else {
        return Ok(());
    };
    SENT.store(0, Ordering::Relaxed);
    let mut file = (OpenOptions::new().read(true).write(true)).open(folder.join("count"))?;
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let numbers: Option<Vec<u32>> = text.split_whitespace().map(|n| n.parse().ok()).collect();
    let Some([used, most]) = numbers.as_deref() else {
        return Err(io::Error::other(
            "the count of live requests is not readable",
        ));
    };
    if *used >= (*most).min(limits::LIVE_REQUESTS_MAX) {
        return Err(io::Error::other("the live requests are used up"));
    }
    file.rewind()?;
    file.set_len(0)?;
    writeln!(file, "{} {most}", used + 1)?;
    file.sync_all()
}

/// Notes how a request ended, or the handshake of a socket, whose answer has nothing `finished`.
pub fn note(
    way: &str,
    whole: bool,
    first: Option<Duration>,
    all: Duration,
    ended: Result<Option<&Finished>, &ModelError>,
) {
    let Some(folder) = &*FOLDER else {
        return;
    };
    let ms = |time: Duration| time.as_secs_f64() * 1e3;
    let mut line = json!({"way": way, "whole": whole, "sent": SENT.load(Ordering::Relaxed),
        "first_ms": first.map(ms), "ms": ms(all)});
    match ended {
        Ok(None) => {}
        Ok(Some(finished)) => {
            let usage = finished.usage;
            line["input"] = (usage.uncached_input + usage.cached_input).into();
            line["cached"] = usage.cached_input.into();
            line["output"] = usage.output.into();
        }
        Err(error) => {
            line["class"] = format!("{:?}", error.class).into();
            line["code"] = error.code.as_deref().into();
        }
    }
    let log = File::options()
        .create(true)
        .append(true)
        .open(folder.join("log"));
    let _ = log.and_then(|mut log| log.write_all(format!("{line}\n").as_bytes()));
}
