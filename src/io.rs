//! Low-level I/O utilities for reading and writing Electrum JSON-RPC messages.
//!
//! This module provides core types and functions for serializing and deserializing Electrum
//! messages—including requests, responses, and notifications—over arbitrary transports.
//!
//! [`Decoder`] and [`encode`] do no I/O, so a custom transport only needs to move bytes.

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{RawIncoming, RawOneOrMany, RawRequest};

/// A sans-io decoder for Electrum's newline-delimited JSON-RPC messages.
///
/// Feed it bytes as they arrive with [`Decoder::feed`], then iterate it for the [`RawIncoming`]s
/// in the complete lines received so far. A batch yields one item per message. A line that isn't
/// valid JSON-RPC yields an error and is skipped.
///
/// ```rust
/// use electrum_streaming_client::io::Decoder;
///
/// let mut decoder = Decoder::new();
/// decoder.feed(b"{\"jsonrpc\":\"2.0\",\"method\":\"blockchain.headers.subscribe\",");
/// assert!(decoder.next().is_none());
/// decoder.feed(b"\"params\":[]}\n");
/// assert!(decoder.next().unwrap().is_ok());
/// ```
#[derive(Debug, Default)]
pub struct Decoder {
    /// Received bytes not yet decoded.
    buf: Vec<u8>,
    /// Number of bytes already checked without finding a newline.
    scanned: usize,
    /// Decoded messages and parse errors waiting to be yielded.
    queue: VecDeque<Result<RawIncoming, serde_json::Error>>,
}

impl Decoder {
    /// Creates an empty decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends bytes received from the server.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Returns whether a message has started but its newline hasn't arrived.
    ///
    /// Use this when the transport closes to check whether the last message was cut short.
    pub fn has_partial_line(&self) -> bool {
        // Only the bytes after the last newline can be part of an unterminated line.
        let tail_start = self.buf[self.scanned..]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| self.scanned + i + 1);
        !self.buf[tail_start..].iter().all(u8::is_ascii_whitespace)
    }
}

impl Iterator for Decoder {
    type Item = Result<RawIncoming, serde_json::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.queue.is_empty() {
            // Decode every complete line at once, so the buffer is drained once per feed.
            let Some(i) = self.buf[self.scanned..].iter().rposition(|&b| b == b'\n') else {
                self.scanned = self.buf.len();
                return None;
            };
            let end = self.scanned + i + 1;
            for line in self.buf[..end].split(|&b| b == b'\n') {
                // Skip empty lines, including the empty slice after the final `\n`.
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match serde_json::from_slice::<RawOneOrMany<RawIncoming>>(line) {
                    Ok(msgs) => self.queue.extend(msgs.into_vec().into_iter().map(Ok)),
                    Err(err) => self.queue.push_back(Err(err)),
                }
            }
            self.buf.drain(..end);
            self.scanned = 0;
        }
        self.queue.pop_front()
    }
}

/// A streaming parser for Electrum JSON-RPC messages from an input reader.
///
/// `ReadStreamer` reads from a source implementing [`std::io::BufRead`] or
/// [`futures::io::AsyncBufRead`] (depending on the API used) and decodes it with a [`Decoder`].
///
/// ### Behavior
///
/// - For **blocking transports**, `ReadStreamer` implements [`Iterator`], yielding one
///   [`RawIncoming`] at a time.
/// - For **async transports**, `ReadStreamer` implements [`futures::Stream`], with the same item
///   type.
///
/// Blank lines are skipped. Malformed lines yield [`InvalidData`](std::io::ErrorKind::InvalidData)
/// and reading continues. A read failure ends the stream. A nonblank final line without a newline
/// yields [`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof).
///
/// ### Examples
///
/// **Blocking I/O**
///
/// ```rust
/// use electrum_streaming_client::io::ReadStreamer;
/// use std::io::BufReader;
///
/// let json_lines = b"{\"jsonrpc\":\"2.0\",\"method\":\"blockchain.headers.subscribe\",\"params\":[]}\n";
/// let reader = BufReader::new(&json_lines[..]);
/// let mut streamer = ReadStreamer::new(reader);
///
/// for msg in streamer {
///     println!("Got message: {:?}", msg);
/// }
/// ```
///
/// **Async I/O**
///
/// ```rust
/// use electrum_streaming_client::io::ReadStreamer;
/// use futures::executor::block_on;
/// use futures::stream::StreamExt;
/// use futures::io::Cursor;
///
/// let json_lines = b"{\"jsonrpc\":\"2.0\",\"method\":\"blockchain.headers.subscribe\",\"params\":[]}\n";
/// let reader = Cursor::new(&json_lines[..]);
/// let mut streamer = ReadStreamer::new(reader);
///
/// block_on(async {
///     while let Some(msg) = streamer.next().await {
///         println!("Got message: {:?}", msg);
///     }
/// });
/// ```
#[derive(Debug)]
pub struct ReadStreamer<R> {
    reader: Option<R>,
    decoder: Decoder,
}

impl<R> ReadStreamer<R> {
    /// Creates a new `ReadStreamer` with the given reader.
    ///
    /// This does not begin reading immediately; call `.next()` (blocking or async) to start
    /// processing messages.
    pub fn new(reader: R) -> Self {
        Self {
            reader: Some(reader),
            decoder: Decoder::new(),
        }
    }

    fn _end(&mut self, err: Option<std::io::Error>) -> Option<std::io::Result<RawIncoming>> {
        self.reader = None;
        if err.is_none() && !self.decoder.has_partial_line() {
            return None;
        }
        self.decoder = Decoder::new();
        Some(Err(
            err.unwrap_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
        ))
    }
}

impl<R: std::io::BufRead> Iterator for ReadStreamer<R> {
    type Item = std::io::Result<RawIncoming>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.decoder.next() {
                return Some(item.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)));
            }
            let reader = self.reader.as_mut()?;
            match reader.fill_buf() {
                Ok([]) => return self._end(None),
                Ok(bytes) => {
                    let n = bytes.len();
                    self.decoder.feed(bytes);
                    reader.consume(n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return self._end(Some(err)),
            }
        }
    }
}

impl<R: futures::AsyncBufRead + Unpin> futures::Stream for ReadStreamer<R> {
    type Item = std::io::Result<RawIncoming>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(item) = this.decoder.next() {
                return Poll::Ready(Some(
                    item.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
                ));
            }
            let reader = match this.reader.as_mut() {
                Some(reader) => reader,
                None => return Poll::Ready(None),
            };
            match futures::ready!(Pin::new(&mut *reader).poll_fill_buf(cx)) {
                Ok([]) => return Poll::Ready(this._end(None)),
                Ok(bytes) => {
                    let n = bytes.len();
                    this.decoder.feed(bytes);
                    Pin::new(reader).consume(n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Poll::Ready(this._end(Some(err))),
            }
        }
    }
}

/// Encodes a JSON-RPC request or batch as a newline-terminated line, as Electrum's
/// line-delimited JSON-RPC protocol expects.
pub fn encode<T: Into<RawOneOrMany<RawRequest>>>(msg: T) -> Vec<u8> {
    let mut b = serde_json::to_vec(&msg.into()).expect("must serialize");
    b.push(b'\n');
    b
}

/// Writes a JSON-RPC request or batch to a blocking writer, followed by a newline.
///
/// The message is serialized using `serde_json` and written as a single line,
/// terminated by `\n`, to comply with Electrum's line-delimited JSON-RPC protocol.
///
/// Returns an error if writing to the underlying writer fails.
///
/// # Parameters
/// - `writer`: A blocking writer implementing [`std::io::Write`].
/// - `msg`: A single or batched [`RawRequest`] to be serialized.
///
/// # Errors
/// Returns a [`std::io::Error`] if the write operation fails.
pub fn blocking_write<W, T>(mut writer: W, msg: T) -> std::io::Result<()>
where
    T: Into<RawOneOrMany<RawRequest>>,
    W: std::io::Write,
{
    writer.write_all(&encode(msg))
}

/// Asynchronously writes a JSON-RPC request or batch to an async writer, followed by a newline.
///
/// The message is serialized using `serde_json` and written as a single line terminated by `\n`,
/// following Electrum's line-delimited JSON-RPC protocol.
///
/// # Parameters
/// - `writer`: An async writer implementing [`futures::io::AsyncWrite`] + [`Unpin`].
/// - `msg`: A single or batched [`RawRequest`] to be serialized.
///
/// # Errors
/// Returns a [`std::io::Error`] if the async write operation fails.
pub async fn async_write<W, T>(mut writer: W, msg: T) -> std::io::Result<()>
where
    T: Into<RawOneOrMany<RawRequest>>,
    W: futures::AsyncWrite + Unpin,
{
    use futures::AsyncWriteExt;
    writer.write_all(&encode(msg)).await
}

/// Asynchronously writes a JSON-RPC request or batch to a tokio async writer, followed by a newline.
///
/// This is the `"tokio"` version of [`async_write`].
#[cfg(feature = "tokio")]
pub async fn tokio_write<W, T>(mut writer: W, msg: T) -> std::io::Result<()>
where
    T: Into<RawOneOrMany<RawRequest>>,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    writer.write_all(&encode(msg)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTIFICATION: &[u8] =
        b"{\"jsonrpc\":\"2.0\",\"method\":\"blockchain.headers.subscribe\",\"params\":[]}\n";

    /// Checks that chunking does not change message order or handling of batches and bad lines.
    #[test]
    fn decoder_handles_split_and_combined_lines() {
        let mut input = NOTIFICATION.to_vec();
        input.extend_from_slice(b"\r\n[{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":5},");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":\"no\"}]\nnot json\n");
        input.extend_from_slice(NOTIFICATION);

        // One byte at a time, and all lines in one feed.
        for chunk_len in [1, input.len()] {
            let mut decoder = Decoder::new();
            let mut out = Vec::new();
            for chunk in input.chunks(chunk_len) {
                decoder.feed(chunk);
                out.extend(&mut decoder);
            }
            assert!(!decoder.has_partial_line());
            assert_eq!(out.len(), 5);
            assert!(matches!(out[0], Ok(RawIncoming::Notification(_))));
            assert!(matches!(out[1], Ok(RawIncoming::Response(ref r)) if r.id == 1));
            assert!(matches!(out[2], Ok(RawIncoming::Response(ref r)) if r.id == 2));
            assert!(out[3].is_err());
            assert!(matches!(out[4], Ok(RawIncoming::Notification(_))));
        }
    }

    /// Checks that only an unfinished message counts as partial.
    #[test]
    fn decoder_partial_line_ignores_complete_lines() {
        let mut decoder = Decoder::new();
        decoder.feed(NOTIFICATION);
        decoder.feed(NOTIFICATION);
        assert!(
            !decoder.has_partial_line(),
            "complete lines, not yet decoded"
        );
        decoder.feed(b" \r\n\t");
        assert!(!decoder.has_partial_line(), "trailing whitespace only");
        decoder.feed(b"{");
        assert!(decoder.has_partial_line());
        assert_eq!(decoder.by_ref().count(), 2);
        assert!(decoder.has_partial_line());
        decoder.feed(&NOTIFICATION[1..]);
        assert!(!decoder.has_partial_line(), "partial line now complete");
    }

    /// Checks that a single request and a batch each serialize to one newline-terminated line.
    #[test]
    fn encode_emits_one_line_for_single_and_batch() {
        let req = RawRequest::new(1, "server.ping".into(), vec![]);
        let single = encode(req.clone());
        let batch = encode(vec![req.clone(), req]);
        for (line, is_batch) in [(single, false), (batch, true)] {
            assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
            assert_eq!(line.last(), Some(&b'\n'));
            let value = serde_json::from_slice::<serde_json::Value>(&line).unwrap();
            assert_eq!(value.is_array(), is_batch);
        }
    }

    /// Checks that empty streams and trailing whitespace do not produce EOF errors.
    #[test]
    fn read_streamer_accepts_empty_input_and_blank_tail() {
        assert!(read_blocking_and_async(&[]).is_empty());
        let out = read_blocking_and_async(&[Ok(NOTIFICATION), Ok(b" \r\n ")]);
        assert_eq!(out, [Ok(())]);
    }

    /// Checks that a missing final newline causes an EOF error even when the JSON is complete.
    #[test]
    fn read_streamer_reports_eof_without_final_newline() {
        let without_newline = &NOTIFICATION[..NOTIFICATION.len() - 1];
        let out = read_blocking_and_async(&[Ok(NOTIFICATION), Ok(without_newline)]);
        assert_eq!(out, [Ok(()), Err(io::ErrorKind::UnexpectedEof)]);
    }

    /// Checks that malformed lines produce errors without hiding the next valid message.
    #[test]
    fn read_streamer_continues_past_invalid_lines() {
        use std::io::ErrorKind::InvalidData;
        let out = read_blocking_and_async(&[Ok(b"not json\n{\n\n"), Ok(NOTIFICATION)]);
        assert_eq!(out, [Err(InvalidData), Err(InvalidData), Ok(())]);
    }

    /// Checks that an interrupted read is retried and a connection reset ends the stream.
    #[test]
    fn read_streamer_retries_interrupted_and_ends_on_error() {
        use std::io::ErrorKind::{ConnectionReset, Interrupted};
        let out = read_blocking_and_async(&[
            Ok(&NOTIFICATION[..10]),
            Err(Interrupted),
            Ok(&NOTIFICATION[10..]),
            Err(ConnectionReset),
            Ok(NOTIFICATION),
        ]);
        assert_eq!(out, [Ok(()), Err(ConnectionReset)]);
    }

    /// Feeds scripted byte chunks and one-shot read errors, then signals EOF.
    struct ScriptedReader(VecDeque<Result<&'static [u8], io::ErrorKind>>);

    impl io::Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.front_mut() {
                Some(Ok(chunk)) => {
                    let len = io::Read::read(chunk, buf)?;
                    if chunk.is_empty() {
                        self.0.pop_front();
                    }
                    Ok(len)
                }
                Some(Err(kind)) => {
                    let err = (*kind).into();
                    self.0.pop_front();
                    Err(err)
                }
                None => Ok(0),
            }
        }
    }

    impl futures::AsyncRead for ScriptedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(io::Read::read(self.get_mut(), buf))
        }
    }

    /// Runs the steps through the blocking and async `ReadStreamer`, checks they agree,
    /// and returns each item as `Ok(())` or its error kind.
    fn read_blocking_and_async(
        steps: &[Result<&'static [u8], io::ErrorKind>],
    ) -> Vec<Result<(), io::ErrorKind>> {
        use futures::StreamExt;
        let reader = || ScriptedReader(steps.iter().copied().collect());
        let simplify = |r: io::Result<RawIncoming>| r.map(|_| ()).map_err(|e| e.kind());
        let blocking_reader = ReadStreamer::new(io::BufReader::new(reader()));
        let async_reader = ReadStreamer::new(futures::io::BufReader::new(reader()));
        let blocking = Iterator::map(blocking_reader, simplify).collect::<Vec<_>>();
        let streamed =
            futures::executor::block_on(StreamExt::map(async_reader, simplify).collect::<Vec<_>>());
        assert_eq!(blocking, streamed);
        blocking
    }
}
