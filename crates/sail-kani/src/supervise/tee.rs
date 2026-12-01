//! Forward `cbmc`'s standard output to the driver, and make its digest and
//! private copy beside it.
//!
//! The forwarding thread reads a chunk, writes all of it to the driver, and
//! only then hands a copy of the bytes read to the evidence thread through a
//! bounded queue; the evidence thread hashes and spools it and returns the
//! buffer for reuse. So
//! the driver gets every byte first and in order, and CBMC no longer waits for
//! the digest or the spool write. The queue applies back-pressure, never
//! drops a chunk. Any failure of the evidence side (no thread, a closed
//! queue, a buffer that cannot be allocated) leaves forwarding untouched and
//! marks the evidence lost, which makes the harness no claim. When the thread
//! cannot be started the same work runs inline, as before.

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};

use sha2::{Digest as _, Sha256};

/// Read size. A pipe read returns at most what the pipe holds, so this only
/// bounds a read; it is not a delay.
pub(super) const CHUNK: usize = 1 << 20;
/// Chunks queued for the evidence thread before forwarding waits for it.
const QUEUE: usize = 8;

/// What forwarding saw.
#[derive(Debug)]
pub(super) struct Teed<S> {
    /// Bytes read from the tool.
    pub(super) bytes: u64,
    /// SHA-256 of those bytes; empty when the evidence was lost.
    pub(super) sha256: String,
    /// Every byte read was written to the driver.
    pub(super) forwarded: bool,
    /// The stream reached end of file.
    pub(super) ended: bool,
    /// The private copy, when every byte was written to it.
    pub(super) copy: Option<S>,
    /// Why the digest and copy do not cover the stream, when they do not.
    pub(super) lost: Option<String>,
}

/// One message to the evidence thread.
pub(super) enum Message<S> {
    /// The private copy to write; sent first.
    Spool(S),
    /// The next forwarded bytes, in order.
    Chunk(Vec<u8>),
}

/// The evidence thread's work: hash and spool every chunk in order, and hand
/// each buffer back for reuse. A failed spool write drops the copy only.
pub(super) fn evidence<S: Write>(
    messages: Receiver<Message<S>>,
    spare: &Sender<Vec<u8>>,
) -> (String, Option<S>) {
    let mut digest = Sha256::new();
    let mut spool = None;
    for message in messages {
        match message {
            Message::Spool(file) => spool = Some(file),
            Message::Chunk(mut chunk) => {
                digest.update(&chunk);
                if spool
                    .as_mut()
                    .is_some_and(|file: &mut S| file.write_all(&chunk).is_err())
                {
                    spool = None;
                }
                chunk.clear();
                let _ = spare.send(chunk);
            }
        }
    }
    (format!("{:x}", digest.finalize()), spool)
}

/// The evidence thread's entry point, replaceable in tests.
pub(super) type Worker<S> = fn(Receiver<Message<S>>, &Sender<Vec<u8>>) -> (String, Option<S>);

/// Forward `source` to `sink` until end of file or a read error, flushing
/// after each chunk only when `flush_each` (a buffered sink).
pub(super) fn forward<R, W, S>(source: R, sink: W, flush_each: bool, spool: Option<S>) -> Teed<S>
where
    R: Read,
    W: Write,
    S: Write + Send + 'static,
{
    forward_with(source, sink, flush_each, spool, evidence::<S>)
}

/// [`forward`] with the evidence thread's work given.
pub(super) fn forward_with<R, W, S>(
    source: R,
    sink: W,
    flush_each: bool,
    spool: Option<S>,
    worker: Worker<S>,
) -> Teed<S>
where
    R: Read,
    W: Write,
    S: Write + Send + 'static,
{
    let (sender, messages) = mpsc::sync_channel::<Message<S>>(QUEUE);
    let (spare_sender, spare) = mpsc::channel::<Vec<u8>>();
    let thread = std::thread::Builder::new()
        .name("tee".into())
        .spawn(move || worker(messages, &spare_sender));
    let Ok(thread) = thread else {
        return inline(source, sink, flush_each, spool);
    };
    let mut lost = None;
    let mut sender = Some(sender);
    if let Some(spool) = spool
        && sender
            .as_ref()
            .is_some_and(|sender| sender.send(Message::Spool(spool)).is_err())
    {
        lost = Some("the output evidence thread stopped".to_owned());
        sender = None;
    }
    let mut teed = threaded(source, sink, flush_each, sender, &spare, &mut lost);
    match thread.join() {
        Ok((sha256, copy)) if lost.is_none() => {
            teed.sha256 = sha256;
            teed.copy = copy;
        }
        Ok(_) => {}
        Err(_) => lost = Some("the output evidence thread failed".to_owned()),
    }
    if lost.is_some() {
        teed.sha256 = String::new();
        teed.copy = None;
    }
    teed.lost = lost;
    teed
}

/// A chunk holding a copy of `bytes`: a buffer the evidence thread is done
/// with, or a new one. Only the bytes read are copied; a returned buffer is
/// never refilled to its full size, so a short pipe read costs its own length,
/// not [`CHUNK`]. `None` when no buffer can be allocated.
fn next_chunk(spare: &Receiver<Vec<u8>>, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut chunk = spare.try_recv().unwrap_or_default();
    chunk.clear();
    chunk.try_reserve_exact(CHUNK.max(bytes.len())).ok()?;
    chunk.extend_from_slice(bytes);
    Some(chunk)
}

fn write<W: Write>(sink: &mut W, bytes: &[u8], flush_each: bool) -> bool {
    sink.write_all(bytes)
        .and_then(|()| if flush_each { sink.flush() } else { Ok(()) })
        .is_ok()
}

fn threaded<R: Read, W: Write, S>(
    mut source: R,
    mut sink: W,
    flush_each: bool,
    mut sender: Option<SyncSender<Message<S>>>,
    spare: &Receiver<Vec<u8>>,
    lost: &mut Option<String>,
) -> Teed<S> {
    let mut teed = Teed {
        bytes: 0,
        sha256: String::new(),
        forwarded: true,
        ended: false,
        copy: None,
        lost: None,
    };
    let mut buffer = vec![0_u8; CHUNK];
    loop {
        let count = match source.read(&mut buffer) {
            Ok(0) => {
                teed.ended = true;
                break;
            }
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        // The driver first.
        if teed.forwarded && !write(&mut sink, &buffer[..count], flush_each) {
            teed.forwarded = false;
        }
        teed.bytes += count as u64;
        let Some(queue) = sender.as_ref() else {
            continue;
        };
        let Some(chunk) = next_chunk(spare, &buffer[..count]) else {
            *lost = Some("cannot allocate an output evidence buffer".into());
            sender = None;
            continue;
        };
        if queue.send(Message::Chunk(chunk)).is_err() {
            *lost = Some("the output evidence thread stopped".into());
            sender = None;
        }
    }
    teed
}

/// The same work on one thread: forward, then hash and spool, chunk by chunk.
fn inline<R: Read, W: Write, S: Write>(
    mut source: R,
    mut sink: W,
    flush_each: bool,
    mut copy: Option<S>,
) -> Teed<S> {
    let mut teed = Teed {
        bytes: 0,
        sha256: String::new(),
        forwarded: true,
        ended: false,
        copy: None,
        lost: None,
    };
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; CHUNK];
    loop {
        let count = match source.read(&mut buffer) {
            Ok(0) => {
                teed.ended = true;
                break;
            }
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let bytes = &buffer[..count];
        if teed.forwarded && !write(&mut sink, bytes, flush_each) {
            teed.forwarded = false;
        }
        digest.update(bytes);
        teed.bytes += count as u64;
        if copy
            .as_mut()
            .is_some_and(|file| file.write_all(bytes).is_err())
        {
            copy = None;
        }
    }
    teed.sha256 = format!("{:x}", digest.finalize());
    teed.copy = copy;
    teed
}

#[cfg(test)]
mod tests;
