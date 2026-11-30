use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;

/// A pipe-like source: the bytes in irregular reads, then end of file or an
/// error.
struct Source {
    data: Vec<u8>,
    at: usize,
    reads: usize,
    fail_at_end: bool,
}

impl Source {
    fn new(data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            at: 0,
            reads: 0,
            fail_at_end: false,
        }
    }
}

impl Read for Source {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reads += 1;
        if self.reads % 7 == 3 {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        if self.at == self.data.len() {
            return if self.fail_at_end {
                Err(std::io::Error::other("read failed"))
            } else {
                Ok(0)
            };
        }
        // 1 byte, a pipe's 64 KiB, an odd size, and a whole buffer in turn.
        let want = [1, 65_536, 12_345, buffer.len()][self.reads % 4];
        let count = want.min(buffer.len()).min(self.data.len() - self.at);
        buffer[..count].copy_from_slice(&self.data[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

fn data(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// Byte equality without printing megabytes on failure.
fn same(a: &[u8], b: &[u8]) -> bool {
    a == b
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The private copy as a test sees it.
#[derive(Clone, Default)]
struct Spool {
    bytes: Arc<std::sync::Mutex<Vec<u8>>>,
    fail_after: Option<usize>,
    /// Bytes the driver had when each write began; a write may not run ahead.
    forwarded: Option<Arc<AtomicU64>>,
    ahead: Arc<AtomicBool>,
}

impl Write for Spool {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut kept = self
            .bytes
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?;
        if self
            .fail_after
            .is_some_and(|limit| kept.len() + bytes.len() > limit)
        {
            return Err(std::io::Error::other("disk full"));
        }
        if let Some(forwarded) = &self.forwarded
            && forwarded.load(Ordering::SeqCst) < (kept.len() + bytes.len()) as u64
        {
            self.ahead.store(true, Ordering::SeqCst);
        }
        kept.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Spool {
    fn contents(&self) -> Vec<u8> {
        self.bytes
            .lock()
            .map(|bytes| bytes.clone())
            .unwrap_or_default()
    }
}

/// The driver's end, counting what it has received.
struct Driver {
    bytes: Vec<u8>,
    count: Arc<AtomicU64>,
    fail_after: Option<usize>,
}

impl Write for Driver {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self
            .fail_after
            .is_some_and(|limit| self.bytes.len() + bytes.len() > limit)
        {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        self.bytes.extend_from_slice(bytes);
        self.count.fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn driver() -> Driver {
    Driver {
        bytes: Vec::new(),
        count: Arc::new(AtomicU64::new(0)),
        fail_after: None,
    }
}

/// Every size around the chunk and queue bounds: the driver gets exactly the
/// tool's bytes, each before the evidence side sees it, and the digest and
/// private copy are those of the bytes, as the one-thread tee made them.
#[test]
fn the_threaded_tee_forwards_and_records_exactly_what_the_inline_tee_did() {
    for len in [
        0,
        1,
        4096,
        CHUNK - 1,
        CHUNK,
        CHUNK + 1,
        (QUEUE + 3) * CHUNK + 17,
    ] {
        let bytes = data(len);
        let mut sink = driver();
        let spool = Spool {
            forwarded: Some(Arc::clone(&sink.count)),
            ..Spool::default()
        };
        let teed = forward(Source::new(&bytes), &mut sink, false, Some(spool.clone()));
        assert!(sink.bytes == bytes, "forwarded bytes differ at {len}");
        assert!(
            !spool.ahead.load(Ordering::SeqCst),
            "evidence ran ahead at {len}"
        );
        assert_eq!(teed.bytes, len as u64);
        assert_eq!(teed.sha256, sha256(&bytes));
        assert!(teed.forwarded && teed.ended && teed.lost.is_none());
        assert!(teed.copy.is_some());
        assert!(spool.contents() == bytes, "private copy differs at {len}");

        let mut inline_sink = driver();
        let inline_spool = Spool::default();
        let reference = inline(
            Source::new(&bytes),
            &mut inline_sink,
            true,
            Some(inline_spool.clone()),
        );
        assert!(same(&inline_sink.bytes, &sink.bytes));
        assert!(same(&inline_spool.contents(), &spool.contents()));
        assert_eq!(
            (
                reference.bytes,
                &reference.sha256,
                reference.forwarded,
                reference.ended
            ),
            (teed.bytes, &teed.sha256, teed.forwarded, teed.ended)
        );
    }
}

fn slow(messages: Receiver<Message<Spool>>, spare: &Sender<Vec<u8>>) -> (String, Option<Spool>) {
    std::thread::sleep(std::time::Duration::from_millis(50));
    evidence(messages, spare)
}

/// A slow evidence side holds forwarding back; it never drops a chunk.
#[test]
fn a_slow_evidence_thread_applies_back_pressure_without_loss() {
    let bytes = data((QUEUE * 2) * CHUNK + 5);
    let mut sink = driver();
    let spool = Spool::default();
    let teed = forward_with(
        Source::new(&bytes),
        &mut sink,
        false,
        Some(spool.clone()),
        slow,
    );
    assert!(same(&sink.bytes, &bytes));
    assert_eq!(teed.sha256, sha256(&bytes));
    assert!(same(&spool.contents(), &bytes));
    assert!(teed.lost.is_none() && teed.copy.is_some());
}

/// A failed spool write drops the copy only, as before: the digest still
/// covers the stream and the driver still gets every byte.
#[test]
fn a_failed_spool_write_drops_only_the_copy() {
    let bytes = data(3 * CHUNK);
    let mut sink = driver();
    let spool = Spool {
        fail_after: Some(CHUNK),
        ..Spool::default()
    };
    let teed = forward(Source::new(&bytes), &mut sink, false, Some(spool));
    assert!(same(&sink.bytes, &bytes));
    assert_eq!(teed.sha256, sha256(&bytes));
    assert!(teed.copy.is_none());
    assert!(teed.lost.is_none());
}

fn closed(messages: Receiver<Message<Spool>>, _: &Sender<Vec<u8>>) -> (String, Option<Spool>) {
    drop(messages);
    (sha256(b"not the stream"), None)
}

fn stops_after_one(
    messages: Receiver<Message<Spool>>,
    spare: &Sender<Vec<u8>>,
) -> (String, Option<Spool>) {
    let mut seen = 0;
    for message in &messages {
        if let Message::Chunk(chunk) = message {
            seen += 1;
            let _ = spare.send(chunk);
            if seen == 1 {
                break;
            }
        }
    }
    drop(messages);
    (sha256(b"partial"), Some(Spool::default()))
}

/// The evidence thread stopping, at once or midway, loses the digest and the
/// copy and says so; forwarding is unchanged.
#[test]
fn a_closed_evidence_queue_loses_the_evidence_not_the_stream() {
    let bytes = data(4 * CHUNK + 3);
    for worker in [closed as Worker<Spool>, stops_after_one] {
        let mut sink = driver();
        let teed = forward_with(
            Source::new(&bytes),
            &mut sink,
            false,
            Some(Spool::default()),
            worker,
        );
        assert!(same(&sink.bytes, &bytes));
        assert!(teed.forwarded && teed.ended);
        assert_eq!(teed.bytes, bytes.len() as u64);
        assert_eq!(
            teed.lost.as_deref(),
            Some("the output evidence thread stopped")
        );
        assert_eq!(teed.sha256, "");
        assert!(teed.copy.is_none());
    }
}

/// A driver that stops reading, or a tool stream that fails, is recorded
/// as such; the evidence of what was read is still exact.
#[test]
fn driver_and_source_failures_are_recorded() {
    let bytes = data(2 * CHUNK);
    let mut sink = Driver {
        fail_after: Some(CHUNK / 2),
        ..driver()
    };
    let spool = Spool::default();
    let teed = forward(Source::new(&bytes), &mut sink, false, Some(spool.clone()));
    assert!(!teed.forwarded && teed.ended);
    assert_eq!(teed.sha256, sha256(&bytes));
    assert!(same(&spool.contents(), &bytes));

    let mut source = Source::new(&bytes);
    source.fail_at_end = true;
    let mut sink = driver();
    let teed = forward(source, &mut sink, false, Some(Spool::default()));
    assert!(teed.forwarded && !teed.ended);
    assert!(same(&sink.bytes, &bytes));
    assert_eq!(teed.sha256, sha256(&bytes));
}
