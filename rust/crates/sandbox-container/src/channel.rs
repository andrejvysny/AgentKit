//! The guest channel of one machine: one control connection, a writer
//! task that owns the write half (frames of one request are written back
//! to back), and a reader task that decodes frames, checks each reply
//! against its request ([`Expect`]) and hands it to the waiting caller.
//!
//! Requests run concurrently and are matched by id. Data streams are
//! collected by the reader itself, bounded by the request before a byte is
//! stored, so a slow caller never holds the reader up. Anything that
//! breaks the protocol (an undecodable frame, a reply for no request, a
//! reply of the wrong kind, a malformed or oversized stream) closes the
//! channel; the machine is then unreachable for good.
//!
//! A caller that was cancelled (an aborted read) leaves its slot behind: the
//! guest's answer still comes, so its data stream is checked to its end,
//! within the bytes the request allowed, and dropped unbuffered. A caller
//! that times out leaves a slot too, so a late complete reply can be
//! discarded, but a late data stream for it is rejected before buffering,
//! and a second timeout without an answered request in between closes the
//! channel. A guest that leaves [`SLOTS_MAX`] requests unanswered is treated
//! as broken.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agentkit_sandbox_proto::guest::{Reply, ReplyEnvelope, Request};
use agentkit_sandbox_proto::{
    DataFrame, DataReceiver, Envelope, Frame, FrameDecoder, StreamError, data_frames,
    encode_control, encode_data, parse_control,
};

/// The data stream that follows a request.
pub(crate) enum OutData {
    /// Bytes held in memory, sent as frames.
    Bytes(Vec<u8>),
    /// Chunks of at most one data frame each, sent as they come; the
    /// terminator follows when the sender is dropped. The stream's length
    /// is the request's to check: one that ends short or long is refused by
    /// the guest, never taken as complete.
    Chunks(mpsc::Receiver<Vec<u8>>),
}
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::expect::{Expect, Verdict};

/// Requests waiting for a reply, answered or abandoned, at once.
pub(crate) const SLOTS_MAX: usize = 256;
/// Requests queued for the writer.
const QUEUE_DEPTH: usize = 64;
/// Bytes read from the socket per call.
const READ_CHUNK: usize = 64 * 1024;
/// Bound a peer that stops reading while a host request is being written.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum aggregate reply data buffered by one channel; one maximum file export fits.
const STREAM_BUDGET: u64 = 64 * 1024 * 1024;

/// A complete reply and the bytes of its data stream (empty without one).
#[derive(Debug)]
pub(crate) struct Response {
    pub(crate) reply: Reply,
    pub(crate) bytes: Vec<u8>,
}

/// Why a request got no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChannelError {
    /// The channel is closed; the text says why.
    Closed(String),
    /// No complete reply within the request's time.
    Timeout,
    /// The request does not fit one control frame; nothing was sent.
    TooLarge(String),
}

struct Slot {
    expect: Expect,
    /// Closed once the caller is gone, timed out or cancelled.
    tx: oneshot::Sender<Response>,
    stream: Option<Stream>,
    /// The caller timed out.
    abandoned: bool,
}

/// The data stream of one reply.
struct Stream {
    header: Reply,
    /// `None` once the caller was cancelled: the rest is only checked.
    receiver: Option<DataReceiver>,
    len: u64,
    next_seq: u64,
    got: u64,
}

impl Stream {
    /// The framing rules of [`DataReceiver`] without keeping the bytes.
    fn check(&mut self, data: &DataFrame) -> Result<(), StreamError> {
        if data.seq != self.next_seq {
            return Err(StreamError::OutOfOrder {
                expected: self.next_seq,
                got: data.seq,
            });
        }
        self.next_seq = self.next_seq.saturating_add(1);
        if data.bytes.is_empty() && self.got != self.len {
            return Err(StreamError::TooShort {
                expected: self.len,
                got: self.got,
            });
        }
        self.got += data.bytes.len() as u64;
        if self.got > self.len {
            return Err(StreamError::TooLong { expected: self.len });
        }
        Ok(())
    }
}

#[derive(Default)]
struct Pending {
    closed: Option<String>,
    slots: HashMap<u64, Slot>,
    /// Timeouts since a request was last answered in time.
    timeouts: usize,
    /// Announced bytes of the streams being collected.
    stream_bytes: u64,
}

struct Shared {
    pending: Mutex<Pending>,
    cancel: CancellationToken,
    on_close: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Close once: the first reason sticks, every waiter is answered
    /// `Closed`, both tasks stop.
    fn shut(&self, reason: String) {
        let mut pending = lock(&self.pending);
        let first = pending.closed.is_none();
        pending.closed.get_or_insert(reason);
        pending.slots.clear();
        drop(pending);
        self.cancel.cancel();
        if first {
            let hook = lock(&self.on_close).take();
            if let Some(callback) = hook {
                callback();
            }
        }
    }

    fn reason(&self) -> String {
        lock(&self.pending)
            .closed
            .clone()
            .unwrap_or_else(|| "the channel is closed".to_owned())
    }

    /// Route one frame; `Err` names the violation.
    fn on_frame(&self, frame: Frame) -> Result<(), String> {
        let mut pending = lock(&self.pending);
        match frame {
            Frame::Control(json) => {
                let envelope: ReplyEnvelope =
                    parse_control(&json).map_err(|error| format!("an invalid reply: {error}"))?;
                pending.on_reply(envelope)
            }
            Frame::Data(data) => pending.on_data(data),
        }
    }
}

impl Pending {
    fn on_reply(&mut self, envelope: ReplyEnvelope) -> Result<(), String> {
        let id = envelope.id;
        let slot = self
            .slots
            .get_mut(&id)
            .ok_or_else(|| format!("a reply to no request ({id})"))?;
        if slot.stream.is_some() {
            return Err(format!("a second reply to request {id}"));
        }
        match slot.expect.verdict(&envelope.body) {
            Verdict::Violation(why) => Err(format!("{why} (request {id})")),
            Verdict::Stream(len) => {
                if slot.abandoned {
                    return Err(format!("a data stream arrived for abandoned request {id}"));
                }
                // A cancelled caller's stream is not kept, so it takes
                // nothing from the budget; its request bounds it.
                let kept = !slot.tx.is_closed();
                if kept {
                    if self.stream_bytes.saturating_add(len) > STREAM_BUDGET {
                        return Err(format!(
                            "reply streams exceed the {STREAM_BUDGET}-byte channel budget"
                        ));
                    }
                    self.stream_bytes += len;
                }
                slot.stream = Some(Stream {
                    header: envelope.body,
                    receiver: kept.then(|| DataReceiver::new(id, len)),
                    len,
                    next_seq: 0,
                    got: 0,
                });
                Ok(())
            }
            Verdict::Complete => {
                self.complete(id, envelope.body, Vec::new());
                Ok(())
            }
        }
    }

    fn on_data(&mut self, data: DataFrame) -> Result<(), String> {
        let id = data.id;
        let Some(Slot {
            tx,
            stream: Some(stream),
            ..
        }) = self.slots.get_mut(&id)
        else {
            return Err(format!("data for no open stream ({id})"));
        };
        if tx.is_closed() && stream.receiver.take().is_some() {
            self.stream_bytes -= stream.len;
        }
        let broken = |error| format!("a broken data stream: {error}");
        let ended = data.bytes.is_empty();
        stream.check(&data).map_err(broken)?;
        let bytes = match &mut stream.receiver {
            Some(receiver) => receiver.accept(data).map_err(broken)?,
            None => None,
        };
        if ended && let Some(stream) = self.slots.get_mut(&id).and_then(|s| s.stream.take()) {
            if stream.receiver.is_some() {
                self.stream_bytes -= stream.len;
            }
            self.complete(id, stream.header, bytes.unwrap_or_default());
        }
        Ok(())
    }

    /// Hand the reply on; a caller that gave up no longer listens.
    fn complete(&mut self, id: u64, reply: Reply, bytes: Vec<u8>) {
        if let Some(slot) = self.slots.remove(&id)
            && slot.tx.send(Response { reply, bytes }).is_ok()
        {
            self.timeouts = 0;
        }
    }
}

struct Outgoing {
    control: Vec<u8>,
    data: Option<(u64, OutData)>,
}

/// The host end of one guest channel. Dropping it closes the channel.
pub(crate) struct Channel {
    outgoing: mpsc::Sender<Outgoing>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
}

impl Channel {
    /// Serve `stream`: start the reader and the writer.
    pub(crate) fn start(stream: UnixStream) -> Self {
        let (read, write) = stream.into_split();
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            cancel: CancellationToken::new(),
            on_close: Mutex::new(None),
        });
        let (outgoing, queue) = mpsc::channel(QUEUE_DEPTH);
        tokio::spawn(read_loop(read, shared.clone()));
        tokio::spawn(write_loop(write, queue, shared.clone()));
        Self {
            outgoing,
            shared,
            next_id: AtomicU64::new(1),
        }
    }

    /// Send `body` (and `data` as its stream) and wait for the reply, all
    /// within `timeout`. The frames of one request are written back to
    /// back: a streamed request holds the requests queued after it until
    /// its stream ends.
    pub(crate) async fn request(
        &self,
        body: &Request,
        data: Option<OutData>,
        expect: Expect,
        timeout: Duration,
    ) -> Result<Response, ChannelError> {
        let deadline = Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let control = encode_control(&Envelope::new(id, body))
            .map_err(|error| ChannelError::TooLarge(error.to_string()))?;
        let reply = self.register(id, expect)?;
        let message = Outgoing {
            control,
            data: data.map(|bytes| (id, bytes)),
        };
        match tokio::time::timeout_at(deadline, self.outgoing.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(self.closed()),
            Err(_) => {
                // Never queued: no reply can come, so the slot goes.
                lock(&self.shared.pending).slots.remove(&id);
                return Err(ChannelError::Timeout);
            }
        }
        match tokio::time::timeout_at(deadline, reply).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => Err(self.closed()),
            Err(_) => {
                // Do not let repeated abandoned requests pin slots forever.
                let (close, streaming) = {
                    let mut pending = lock(&self.shared.pending);
                    let streaming = if let Some(slot) = pending.slots.get_mut(&id) {
                        slot.abandoned = true;
                        slot.stream.is_some()
                    } else {
                        false
                    };
                    pending.timeouts += 1;
                    (pending.timeouts >= 2, streaming)
                };
                if close || streaming {
                    self.shared
                        .shut("the guest repeatedly timed out requests".to_owned());
                }
                Err(ChannelError::Timeout)
            }
        }
    }

    fn register(
        &self,
        id: u64,
        expect: Expect,
    ) -> Result<oneshot::Receiver<Response>, ChannelError> {
        let mut pending = lock(&self.shared.pending);
        if let Some(reason) = &pending.closed {
            return Err(ChannelError::Closed(reason.clone()));
        }
        if pending.slots.len() >= SLOTS_MAX {
            drop(pending);
            let reason = format!("the guest left {SLOTS_MAX} requests unanswered");
            self.shared.shut(reason.clone());
            return Err(ChannelError::Closed(reason));
        }
        let (tx, rx) = oneshot::channel();
        let slot = Slot {
            expect,
            tx,
            stream: None,
            abandoned: false,
        };
        pending.slots.insert(id, slot);
        Ok(rx)
    }

    fn closed(&self) -> ChannelError {
        ChannelError::Closed(self.shared.reason())
    }

    /// Close the channel for `reason` (a violation found above the frame
    /// level, or a stop). The first reason sticks.
    pub(crate) fn close(&self, reason: &str) {
        self.shared.shut(reason.to_owned());
    }

    pub(crate) fn on_close(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        let invoke = {
            // Lock the hook before testing closed, so shut cannot miss a
            // concurrent registration. It releases pending before taking this lock.
            let mut hook = lock(&self.shared.on_close);
            if lock(&self.shared.pending).closed.is_some() {
                true
            } else {
                *hook = Some(callback.clone());
                false
            }
        };
        if invoke {
            callback();
        }
    }

    /// Why the channel is closed, if it is.
    pub(crate) fn failure(&self) -> Option<String> {
        lock(&self.shared.pending).closed.clone()
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.shared.shut("the host dropped the channel".to_owned());
    }
}

async fn read_loop(mut read: OwnedReadHalf, shared: Arc<Shared>) {
    let reason = tokio::select! {
        reason = pump(&mut read, &shared) => reason,
        () = shared.cancel.cancelled() => return,
    };
    shared.shut(reason);
}

/// Decode and route frames until the channel breaks; answers why.
async fn pump(read: &mut OwnedReadHalf, shared: &Shared) -> String {
    let mut decoder = FrameDecoder::new();
    let mut buf = vec![0; READ_CHUNK];
    loop {
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    if let Err(violation) = shared.on_frame(frame) {
                        return format!("the guest broke the protocol: {violation}");
                    }
                }
                Ok(None) => break,
                Err(error) => return format!("the guest broke the protocol: {error}"),
            }
        }
        match read.read(&mut buf).await {
            Ok(0) => return "the guest closed the channel".to_owned(),
            Ok(read) => decoder.push(&buf[..read]),
            Err(error) => return format!("reading the channel failed: {error}"),
        }
    }
}

async fn write_loop(
    mut write: OwnedWriteHalf,
    mut queue: mpsc::Receiver<Outgoing>,
    shared: Arc<Shared>,
) {
    let outcome = tokio::select! {
        outcome = drain_queue(&mut write, &mut queue) => outcome,
        () = shared.cancel.cancelled() => return,
    };
    if let Err(error) = outcome {
        shared.shut(format!("writing the channel failed: {error}"));
    }
}

/// Write each request's frames back to back until the queue closes.
async fn drain_queue(
    write: &mut OwnedWriteHalf,
    queue: &mut mpsc::Receiver<Outgoing>,
) -> io::Result<()> {
    while let Some(message) = queue.recv().await {
        tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&message.control))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "channel write timed out"))??;
        match message.data {
            None => {}
            Some((id, OutData::Bytes(bytes))) => {
                for frame in data_frames(id, &bytes) {
                    let encoded =
                        encode_data(frame.id, frame.seq, &frame.bytes).map_err(io::Error::other)?;
                    timed_write(write, &encoded).await?;
                }
            }
            Some((id, OutData::Chunks(mut chunks))) => {
                let mut seq = 0;
                while let Some(chunk) = chunks.recv().await {
                    if chunk.is_empty() {
                        continue;
                    }
                    let encoded = encode_data(id, seq, &chunk).map_err(io::Error::other)?;
                    timed_write(write, &encoded).await?;
                    seq += 1;
                }
                let terminator = encode_data(id, seq, &[]).map_err(io::Error::other)?;
                timed_write(write, &terminator).await?;
            }
        }
        tokio::time::timeout(WRITE_TIMEOUT, write.flush())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "channel flush timed out"))??;
    }
    Ok(())
}

async fn timed_write(write: &mut OwnedWriteHalf, bytes: &[u8]) -> io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, write.write_all(bytes))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "channel write timed out"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_sandbox_proto::guest::{OperationState, OutputData};
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn abandoned_reply_stream_is_rejected_before_data_is_buffered() {
        let (tx, _rx) = oneshot::channel();
        let mut pending = Pending::default();
        pending.slots.insert(
            7,
            Slot {
                expect: Expect::Output { max: 1024 },
                tx,
                stream: None,
                abandoned: true,
            },
        );

        let result = pending.on_reply(ReplyEnvelope::new(
            7,
            Reply::OutputData(OutputData {
                state: OperationState::Running,
                next_seq: 0,
                truncated: false,
                eof: false,
                len: 1024,
            }),
        ));
        assert!(result.unwrap_err().contains("abandoned request 7"));
    }

    #[test]
    fn aggregate_reply_stream_budget_allows_one_maximum_export() {
        let mut pending = Pending::default();
        let mut readers = Vec::new();
        for id in [7, 8] {
            let (tx, rx) = oneshot::channel();
            readers.push(rx);
            pending.slots.insert(
                id,
                Slot {
                    expect: Expect::Read { max: STREAM_BUDGET },
                    tx,
                    stream: None,
                    abandoned: false,
                },
            );
        }
        let header = |len| {
            Reply::FileData(agentkit_sandbox_proto::guest::FileData {
                size: len,
                mtime_ms: 0,
                binary: false,
                eof: true,
                len,
                mode: None,
            })
        };
        assert!(
            pending
                .on_reply(ReplyEnvelope::new(7, header(STREAM_BUDGET)))
                .is_ok()
        );
        assert!(
            pending
                .on_reply(ReplyEnvelope::new(8, header(1)))
                .unwrap_err()
                .contains("channel budget")
        );
        assert_eq!(pending.stream_bytes, STREAM_BUDGET);
    }

    /// The guest's end of a channel, driven frame by frame.
    struct Peer {
        stream: UnixStream,
        decoder: FrameDecoder,
    }

    impl Peer {
        /// The id of the next request.
        async fn request(&mut self) -> u64 {
            let mut buf = vec![0; 4096];
            loop {
                if let Some(Frame::Control(json)) = self.decoder.next_frame().unwrap() {
                    let envelope: agentkit_sandbox_proto::guest::RequestEnvelope =
                        parse_control(&json).unwrap();
                    return envelope.id;
                }
                let read = self.stream.read(&mut buf).await.unwrap();
                assert!(read > 0, "the host closed the channel");
                self.decoder.push(&buf[..read]);
            }
        }

        async fn header(&mut self, id: u64, len: u64) {
            let reply = Reply::OutputData(OutputData {
                state: OperationState::Running,
                next_seq: len,
                truncated: false,
                eof: false,
                len,
            });
            self.send(&encode_control(&ReplyEnvelope::new(id, reply)).unwrap())
                .await;
        }

        async fn data(&mut self, id: u64, seq: u64, bytes: &[u8]) {
            self.send(&encode_data(id, seq, bytes).unwrap()).await;
        }

        async fn send(&mut self, frame: &[u8]) {
            self.stream.write_all(frame).await.unwrap();
        }
    }

    fn channel() -> (Arc<Channel>, Peer) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let peer = Peer {
            stream: peer,
            decoder: FrameDecoder::new(),
        };
        (Arc::new(Channel::start(stream)), peer)
    }

    /// An `output` request of at most 8 bytes, waiting `ms` for its answer.
    fn ask(
        channel: &Arc<Channel>,
        ms: u64,
    ) -> tokio::task::JoinHandle<Result<Response, ChannelError>> {
        let channel = channel.clone();
        tokio::spawn(async move {
            let request = Request::Output {
                op: "op".to_owned(),
                after_seq: 0,
                max_bytes: 8,
            };
            let wait = Duration::from_millis(ms);
            channel
                .request(&request, None, Expect::Output { max: 8 }, wait)
                .await
        })
    }

    const LONG_MS: u64 = 10_000;

    /// Cancel `asked` and wait until its slot knows.
    async fn cancel(asked: tokio::task::JoinHandle<Result<Response, ChannelError>>) {
        asked.abort();
        assert!(asked.await.unwrap_err().is_cancelled());
    }

    /// The guest answers one more request on `channel`.
    async fn answers(channel: &Arc<Channel>, peer: &mut Peer) {
        let asked = ask(channel, LONG_MS);
        let id = peer.request().await;
        peer.header(id, 2).await;
        peer.data(id, 0, b"ok").await;
        peer.data(id, 1, b"").await;
        assert_eq!(asked.await.unwrap().unwrap().bytes, b"ok");
        assert_eq!(channel.failure(), None);
        let pending = lock(&channel.shared.pending);
        assert_eq!((pending.slots.len(), pending.stream_bytes), (0, 0));
    }

    /// Why the channel closed.
    async fn closed(channel: &Arc<Channel>) -> String {
        let cancelled = channel.shared.cancel.cancelled();
        tokio::time::timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("the channel stays open");
        channel.failure().unwrap()
    }

    #[tokio::test]
    async fn a_cancelled_callers_stream_is_drained_and_the_channel_stays() {
        let (channel, mut peer) = channel();
        // Cancelled before the reply starts, with another request running.
        let running = ask(&channel, LONG_MS);
        let other = peer.request().await;
        let asked = ask(&channel, LONG_MS);
        let id = peer.request().await;
        cancel(asked).await;
        peer.header(id, 5).await;
        peer.data(id, 0, b"hel").await;
        peer.data(id, 1, b"lo").await;
        peer.data(id, 2, b"").await;
        peer.header(other, 1).await;
        peer.data(other, 0, b"x").await;
        peer.data(other, 1, b"").await;
        assert_eq!(running.await.unwrap().unwrap().bytes, b"x");
        answers(&channel, &mut peer).await;

        // Cancelled in the middle of the stream.
        let asked = ask(&channel, LONG_MS);
        let id = peer.request().await;
        peer.header(id, 5).await;
        peer.data(id, 0, b"hel").await;
        while lock(&channel.shared.pending).stream_bytes == 0 {
            tokio::task::yield_now().await;
        }
        cancel(asked).await;
        peer.data(id, 1, b"lo").await;
        peer.data(id, 2, b"").await;
        answers(&channel, &mut peer).await;
    }

    #[tokio::test]
    async fn a_cancelled_callers_stream_keeps_its_bounds() {
        type Frames = &'static [(u64, &'static [u8])];
        let cases: [(u64, Frames, &str); 4] = [
            (9, &[], "longer than the request allows"),
            (3, &[(0, b"four")], "longer than the announced 3"),
            (3, &[(0, b"a"), (1, b"")], "ended after 1 of 3"),
            (3, &[(1, b"abc")], "sequence 1, expected 0"),
        ];
        for (len, frames, why) in cases {
            let (channel, mut peer) = channel();
            let asked = ask(&channel, LONG_MS);
            let id = peer.request().await;
            cancel(asked).await;
            peer.header(id, len).await;
            for (seq, bytes) in frames {
                peer.data(id, *seq, bytes).await;
            }
            let reason = closed(&channel).await;
            assert!(reason.contains(why), "{reason}");
        }
        // Drained once: more data for it belongs to no request.
        let (channel, mut peer) = channel();
        let asked = ask(&channel, LONG_MS);
        let id = peer.request().await;
        cancel(asked).await;
        peer.header(id, 0).await;
        peer.data(id, 0, b"").await;
        peer.data(id, 1, b"more").await;
        assert!(closed(&channel).await.contains("no open stream"));
    }

    #[tokio::test]
    async fn an_answered_request_forgives_an_earlier_timeout() {
        let (channel, mut peer) = channel();
        for _ in 0..3 {
            let timed_out = ask(&channel, 20).await.unwrap();
            assert_eq!(timed_out.unwrap_err(), ChannelError::Timeout);
            peer.request().await;
            let asked = ask(&channel, LONG_MS);
            let id = peer.request().await;
            peer.header(id, 0).await;
            peer.data(id, 0, b"").await;
            assert!(asked.await.unwrap().is_ok());
            assert_eq!(channel.failure(), None);
        }
        // Two in a row still close it.
        for _ in 0..2 {
            let timed_out = ask(&channel, 20).await.unwrap();
            assert_eq!(timed_out.unwrap_err(), ChannelError::Timeout);
        }
        assert!(closed(&channel).await.contains("repeatedly timed out"));
    }

    #[tokio::test]
    async fn channel_close_hook_runs_once() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let channel = Channel::start(stream);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        channel.on_close(Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        channel.close("test close");
        channel.close("second close");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
