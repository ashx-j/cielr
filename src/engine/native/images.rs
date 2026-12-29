//! The limit on the images of a thread's requests, `HISTORY_IMAGES_MAX_BYTES`. Past it the
//! oldest images become a line of text in every later request, down to
//! `HISTORY_IMAGES_KEEP_BYTES`, so many requests share the one that misses the prompt cache. The
//! log keeps the images, and an `images_left_out` record names the ones left out, so a resume or
//! a fork sends the same bytes.

use std::collections::HashSet;
use std::io;

use super::{Entry, History, Turn, lock, log_failure};
use crate::engine::{Failure, Sink};
use crate::limits::{HISTORY_IMAGES_KEEP_BYTES, HISTORY_IMAGES_MAX_BYTES};
use crate::model::Credentials;
use crate::session;
use crate::session::record::{Record, image_names};

/// What a request holds in place of an image it leaves out.
pub(super) const LEFT_OUT: &str = "[An image was here. It is no longer sent, because the thread holds \
    too many images. If you need it, read its file again or take a new one.]";

/// The image files `entries` leaves out of requests.
pub(super) fn left_out(entries: &[Entry]) -> HashSet<String> {
    let records = entries.iter().filter_map(|entry| match &entry.record {
        Record::ImagesLeftOut(names) => Some(names),
        _ => None,
    });
    records.flatten().cloned().collect()
}

/// The image files a record of the new input names, in order.
pub(super) fn names(record: &Record) -> Vec<String> {
    match record {
        Record::User(body) => image_names(body.get()),
        Record::ToolResult(result) => image_names(result.item.get()),
        _ => Vec::new(),
    }
}

/// The image files a record of the history names, in order.
pub(super) fn images_of(entry: &Entry) -> &[String] {
    entry.record.item().map_or(&[], |item| item.image_files())
}

pub(super) fn history_has_images(history: &History) -> bool {
    (history.entries().iter()).any(|entry| !images_of(entry).is_empty())
}

/// A resume needs only the images the next request will send.
pub(super) fn check_required(history: &History) -> Result<(), session::Error> {
    let entries = history.entries();
    let omitted = left_out(entries);
    for name in entries.iter().flat_map(images_of) {
        if !omitted.contains(name) {
            history.paths().image(name)?;
        }
    }
    Ok(())
}

/// The images to leave out besides those left out already, oldest first. `size` gives the bytes
/// an image takes in a request, and `pending` is what the new input takes. Images the model has
/// not seen yet stay, and so do those of the running turn's prompts, which the turn is about.
fn excess(entries: &[Entry], pending: u64, size: impl Fn(&str) -> u64) -> Vec<String> {
    let left_out = left_out(entries);
    let answered = entries.iter().rposition(|entry| {
        matches!(
            entry.record,
            Record::Assistant(_) | Record::Thinking(_) | Record::ToolCall(_)
        )
    });
    let turn_end = (entries.iter()).rposition(|entry| matches!(entry.record, Record::TurnEnd(_)));
    let mut total = pending;
    let mut old = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let stays = match entry.record {
            Record::ToolResult(_) => Some(index) > answered,
            _ => Some(index) > turn_end,
        };
        for name in images_of(entry) {
            if left_out.contains(name) {
                continue;
            }
            let size = size(name);
            total += size;
            if !stays {
                old.push((name.clone(), size));
            }
        }
    }
    if total <= HISTORY_IMAGES_MAX_BYTES as u64 {
        return Vec::new();
    }
    (old.into_iter())
        .take_while(|(_, size)| {
            let over = total > HISTORY_IMAGES_KEEP_BYTES as u64;
            total -= size;
            over
        })
        .map(|(name, _)| name)
        .collect()
}

impl<C: Credentials, S: Sink> Turn<'_, C, S> {
    /// Leaves the oldest images out of this request and every later one when they pass the limit
    /// together with those of the new input. Logged before the request goes out.
    pub(super) async fn limit_images(&self) -> Result<(), Failure> {
        let thread = self.thread;
        if !history_has_images(&lock(&thread.log).history) {
            return Ok(());
        }
        let pending: Vec<String> = (self.pending.borrow().iter())
            .flat_map(|pending| names(&pending.record))
            .collect();
        let blobs = thread.paths.blobs();
        let logged = thread
            .with_log(move |log| {
                // A missing file fails the request, which names it.
                let size = |name: &str| {
                    let bytes = blobs.join(name).metadata().map_or(0, |file| file.len());
                    bytes.div_ceil(3) * 4
                };
                let pending = pending.iter().map(|name| size(name)).sum();
                let excess = excess(log.history.entries(), pending, size);
                if excess.is_empty() {
                    return Ok(false);
                }
                log.append(vec![Record::ImagesLeftOut(excess)], false)?;
                Ok::<_, io::Error>(true)
            })
            .await
            .map_err(log_failure)?;
        self.wrote.set(self.wrote.get() || logged);
        Ok(())
    }
}
