//! Split-capable blocking TLS stream built on rustls.
//!
//! `rustls::StreamOwned` cannot provide independent read and write halves. This adapter shares
//! the rustls connection state but releases its lock before blocking on socket I/O, allowing
//! reads and writes to progress independently.
//!
//! Only the write half sends TLS records, keeping reads independent of blocked writes.
//! KeyUpdate responses are deferred to the next write or flush.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const CIPHERTEXT_CHUNK: usize = 16 * 1024;

#[derive(Debug)]
struct TlsOutput<W> {
    /// Destination for queued TLS ciphertext.
    writer: W,
    /// TLS ciphertext from rustls before sending it to `writer`.
    /// `offset` marks the already-written prefix.
    pending_ciphertext: Vec<u8>,
    /// Number of leading bytes in `pending_ciphertext` already accepted by `writer`.
    offset: usize,
}

impl<W: Write> TlsOutput<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            pending_ciphertext: Vec::new(),
            offset: 0,
        }
    }

    /// Queues new ciphertext and writes all pending ciphertext.
    fn queue_and_write_ciphertext(&mut self, ciphertext: &[u8]) -> io::Result<()> {
        self.pending_ciphertext.extend_from_slice(ciphertext);
        while self.offset < self.pending_ciphertext.len() {
            match self.writer.write(&self.pending_ciphertext[self.offset..]) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => self.offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        self.pending_ciphertext.clear();
        self.offset = 0;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.queue_and_write_ciphertext(&[])?;
        self.writer.flush()
    }
}

#[derive(Debug)]
struct Shared {
    /// TLS protocol state shared by the read and write halves.
    tls_connection: Mutex<rustls::ClientConnection>,
    /// Extra handle used by either half's `Drop` to interrupt blocking socket I/O.
    shutdown_socket: TcpStream,
    /// Set when the write half is dropped, so the reader reports the resulting EOF as clean.
    writer_dropped: AtomicBool,
}

impl Shared {
    fn tls_connection(&self) -> io::Result<MutexGuard<'_, rustls::ClientConnection>> {
        self.tls_connection
            .lock()
            .map_err(|_poison| io::Error::other("TLS connection state mutex poisoned"))
    }

    fn is_writer_dropped(&self) -> bool {
        self.writer_dropped.load(Ordering::Acquire)
    }

    fn mark_writer_dropped(&self) {
        self.writer_dropped.store(true, Ordering::Release);
    }
}

/// Blocking TLS stream over a TCP socket.
///
/// Use [`into_split`](Self::into_split) to give the read and write threads independent halves.
/// A successful write may still have ciphertext queued; use [`Write::flush`] to report
/// pending socket errors.
#[derive(Debug)]
pub struct TlsStream {
    reader: TlsReadHalf,
    writer: TlsWriteHalf,
}

/// Read half of a split [`TlsStream`].
///
/// Dropping this half shuts down the TCP socket so the writer unblocks.
#[derive(Debug)]
pub struct TlsReadHalf {
    shared: Arc<Shared>,
    read_socket: TcpStream,
    /// Inbound TCP bytes not yet consumed by `read_tls`. Incomplete records live in rustls.
    incoming_ciphertext: Vec<u8>,
}

/// Write half of a split [`TlsStream`].
///
/// Dropping this half shuts down the TCP socket so the reader unblocks and reports EOF.
/// A successful write may still have ciphertext queued; use [`Write::flush`] to report
/// pending socket errors.
#[derive(Debug)]
pub struct TlsWriteHalf {
    shared: Arc<Shared>,
    /// Retains and sends TLS ciphertext produced by the shared connection.
    tls_output: TlsOutput<TcpStream>,
}

impl TlsStream {
    /// `conn` must already have completed the handshake.
    pub(super) fn new(conn: rustls::ClientConnection, tcp: TcpStream) -> io::Result<Self> {
        let read_socket = tcp.try_clone()?;
        let write_socket = tcp.try_clone()?;
        let shared = Arc::new(Shared {
            tls_connection: Mutex::new(conn),
            shutdown_socket: tcp,
            writer_dropped: AtomicBool::new(false),
        });
        Ok(Self {
            reader: TlsReadHalf {
                shared: Arc::clone(&shared),
                read_socket,
                incoming_ciphertext: Vec::new(),
            },
            writer: TlsWriteHalf {
                shared,
                tls_output: TlsOutput::new(write_socket),
            },
        })
    }

    /// Splits this stream into independent read and write halves.
    pub fn into_split(self) -> (TlsReadHalf, TlsWriteHalf) {
        (self.reader, self.writer)
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl Read for TlsReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.read_plaintext(buf) {
            // Our shutdown sends no `close_notify`, so rustls reports truncation; treat it as EOF.
            Err(err)
                if err.kind() == io::ErrorKind::UnexpectedEof
                    && self.shared.is_writer_dropped() =>
            {
                Ok(0)
            }
            result => result,
        }
    }
}

impl TlsReadHalf {
    fn read_plaintext(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(n) = self.try_read_plaintext(buf)? {
                return Ok(n);
            }
            if self.incoming_ciphertext.is_empty() && !self.read_ciphertext()? {
                self.process_incoming_ciphertext()?;
                return match self.try_read_plaintext(buf)? {
                    Some(n) => Ok(n),
                    None => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                };
            }
            self.process_incoming_ciphertext()?;
        }
    }

    /// Reads buffered plaintext without touching the socket.
    /// `None` needs more ciphertext; `Some(0)` is clean TLS EOF.
    fn try_read_plaintext(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut conn = self.shared.tls_connection()?;
        match conn.reader().read(buf) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            other => other.map(Some),
        }
    }

    /// Reads TLS ciphertext into `incoming_ciphertext`; returns `false` on TCP EOF or local close.
    fn read_ciphertext(&mut self) -> io::Result<bool> {
        if self.shared.is_writer_dropped() {
            return Ok(false);
        }
        let mut buf = [0u8; CIPHERTEXT_CHUNK];
        loop {
            match self.read_socket.read(&mut buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.incoming_ciphertext.extend_from_slice(&buf[..n]);
                    return Ok(true);
                }
                Err(_) if self.shared.is_writer_dropped() => return Ok(false),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    /// Feeds `incoming_ciphertext` (or TCP EOF) into rustls.
    fn process_incoming_ciphertext(&mut self) -> io::Result<()> {
        let mut conn = self.shared.tls_connection()?;
        let n = {
            let mut input = self.incoming_ciphertext.as_slice();
            conn.read_tls(&mut input)?
        };
        if n == 0 {
            self.incoming_ciphertext.clear();
        } else {
            self.incoming_ciphertext.drain(..n);
        }
        conn.process_new_packets()
            .map(|_| ())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

impl Drop for TlsReadHalf {
    fn drop(&mut self) {
        let _ = self.shared.shutdown_socket.shutdown(Shutdown::Both);
    }
}

impl TlsWriteHalf {
    fn write_pending_tls(&mut self) -> io::Result<()> {
        let ciphertext = {
            let mut conn = self.shared.tls_connection()?;
            let mut ciphertext = Vec::new();
            drain_tls(&mut conn, &mut ciphertext)?;
            ciphertext
        };
        self.tls_output.queue_and_write_ciphertext(&ciphertext)
    }
}

impl Write for TlsWriteHalf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.write_pending_tls()?;

        let (ciphertext, n) = {
            let mut conn = self.shared.tls_connection()?;
            let mut ciphertext = Vec::new();
            let n = conn.writer().write(buf)?;
            drain_tls(&mut conn, &mut ciphertext)?;
            (ciphertext, n)
        };
        // Plaintext accepted by rustls must be reported as written.
        match self.tls_output.queue_and_write_ciphertext(&ciphertext) {
            Ok(()) => Ok(n),
            Err(_err) if n > 0 => Ok(n),
            Err(err) => Err(err),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_pending_tls()?;
        self.tls_output.flush()
    }
}

impl Drop for TlsWriteHalf {
    fn drop(&mut self) {
        self.shared.mark_writer_dropped();
        let _ = self.shared.shutdown_socket.shutdown(Shutdown::Both);
    }
}

/// Drains queued ciphertext so it can be written after releasing TLS state.
fn drain_tls(conn: &mut rustls::ClientConnection, out: &mut Vec<u8>) -> io::Result<()> {
    // Expose pending KeyUpdate responses to `write_tls`, even during a flush without application data.
    let _ = conn.writer().write(&[])?;
    while conn.wants_write() {
        if conn.write_tls(out)? == 0 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::TlsOutput;
    use std::io::{self, Write};

    /// A test writer that returns scripted write results and records writes and flushes.
    #[derive(Default)]
    struct ScriptedWriter {
        /// For each upcoming write, how many bytes to accept or which error to return.
        write_script: Vec<io::Result<usize>>,
        /// Bytes accepted by the writer so far, in order.
        written: Vec<u8>,
        /// Cumulative byte count recorded once per `flush` call.
        bytes_written_at_flush: Vec<usize>,
    }

    impl Write for ScriptedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            assert!(
                !self.write_script.is_empty(),
                "unexpected write of {} bytes",
                buf.len()
            );
            match self.write_script.remove(0) {
                Ok(n) => {
                    let n = n.min(buf.len());
                    self.written.extend_from_slice(&buf[..n]);
                    Ok(n)
                }
                Err(err) => Err(err),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            self.bytes_written_at_flush.push(self.written.len());
            Ok(())
        }
    }

    /// A retry sends the remaining ciphertext before new bytes without duplicating the prefix.
    #[test]
    fn partial_failure_retries_only_the_unsent_suffix() {
        let mut out = TlsOutput::new(ScriptedWriter {
            write_script: vec![
                Ok(3),
                Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Ok(5),
                Ok(2),
                Ok(2),
            ],
            ..ScriptedWriter::default()
        });
        let err = out.queue_and_write_ciphertext(b"01234567").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(out.writer.written, b"012");
        out.queue_and_write_ciphertext(b"89").unwrap();
        assert_eq!(out.writer.written, b"0123456789");
        out.queue_and_write_ciphertext(b"ab").unwrap();
        assert_eq!(out.writer.written, b"0123456789ab");
    }

    /// An interrupted write is retried without returning the error to the caller.
    #[test]
    fn interrupted_is_retried() {
        let mut out = TlsOutput::new(ScriptedWriter {
            write_script: vec![
                Err(io::Error::from(io::ErrorKind::Interrupted)),
                Ok(2),
                Ok(2),
            ],
            ..ScriptedWriter::default()
        });
        out.queue_and_write_ciphertext(b"wxyz").unwrap();
        assert_eq!(out.writer.written, b"wxyz");
    }

    /// A zero-byte write returns `WriteZero` and leaves the ciphertext queued for retry.
    #[test]
    fn write_zero_is_an_error_and_keeps_pending() {
        let mut out = TlsOutput::new(ScriptedWriter {
            write_script: vec![Ok(0), Ok(4)],
            ..ScriptedWriter::default()
        });
        let err = out.queue_and_write_ciphertext(b"keep").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert!(out.writer.written.is_empty());
        out.queue_and_write_ciphertext(&[]).unwrap();
        assert_eq!(out.writer.written, b"keep");
    }

    /// Flush writes all queued ciphertext before flushing the underlying writer.
    #[test]
    fn flush_drains_pending_then_flushes_writer() {
        let mut out = TlsOutput::new(ScriptedWriter {
            write_script: vec![
                Ok(1),
                Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Ok(3),
            ],
            ..ScriptedWriter::default()
        });
        out.queue_and_write_ciphertext(b"abcd").unwrap_err();
        out.flush().unwrap();
        assert_eq!(out.writer.written, b"abcd");
        out.flush().unwrap();
        assert_eq!(out.writer.bytes_written_at_flush, [4, 4]);
    }
}
