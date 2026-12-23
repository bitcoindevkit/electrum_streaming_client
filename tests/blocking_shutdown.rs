use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use electrum_streaming_client::{
    request, BatchRequest, BlockingClient, BlockingRequestError, ResponseResult,
};

const TIMEOUT: Duration = Duration::from_secs(5);

const PING_RESPONSE: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":null}\n";

/// Reads one message per receive, and reports EOF once the paired sender is dropped.
struct ChannelReader(Receiver<&'static [u8]>);

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let message = self.0.recv().unwrap_or_default();
        buf[..message.len()].copy_from_slice(message);
        Ok(message.len())
    }
}

/// The first receive signals that a write has started, and the second lets it finish.
/// Dropping the receiver causes writes to fail with `BrokenPipe`.
///
/// Requires a zero-capacity channel (`sync_channel(0)`).
struct PausingWriter(SyncSender<()>);

impl Write for PausingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for _ in 0..2 {
            self.0.send(()).map_err(|_| ErrorKind::BrokenPipe)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sends a ping without waiting for its response.
fn send_ping(client: &BlockingClient) -> Receiver<ResponseResult<()>> {
    let mut batch = BatchRequest::new();
    let response = batch.request_blocking(request::Ping);
    client.send_batch(batch).unwrap();
    response
}

/// Checks that both a sent request and one still being written are canceled when the reader exits.
#[test]
fn reader_eof_cancels_pending_requests() {
    let (incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, _events, read_join, write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

    let sent = send_ping(&client);
    writes.recv_timeout(TIMEOUT).unwrap();
    writes.recv_timeout(TIMEOUT).unwrap();
    let blocked = send_ping(&client);
    writes.recv_timeout(TIMEOUT).unwrap();
    drop(incoming);
    read_join.join().unwrap().unwrap();

    for response in [sent, blocked] {
        let err = response.recv_timeout(TIMEOUT).unwrap_err();
        assert_eq!(err, RecvTimeoutError::Disconnected);
    }
    drop(writes);
    write_join.join().unwrap().unwrap_err();
}

#[test]
fn request_after_reader_exit_is_canceled() {
    let (client, _events, read_join, _write_join) =
        BlockingClient::new(std::io::empty(), std::io::sink());
    read_join.join().unwrap().unwrap();

    // Without cancellation `send_request` never returns, so call it on another thread.
    let (result_tx, result) = channel();
    std::thread::spawn(move || result_tx.send(client.send_request(request::Ping)));
    let err = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(matches!(err, BlockingRequestError::Canceled), "{err:?}");
}

/// Checks that a failed write cancels its whole batch, but not a request that was already sent.
#[test]
fn write_error_cancels_only_failed_batch() {
    let (incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, _events, read_join, write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

    let sent = send_ping(&client);
    writes.recv_timeout(TIMEOUT).unwrap();
    writes.recv_timeout(TIMEOUT).unwrap();

    drop(writes);
    let mut batch = BatchRequest::new();
    let failed = [
        batch.request_blocking(request::Ping),
        batch.request_blocking(request::Ping),
    ];
    client.send_batch(batch).unwrap();
    write_join.join().unwrap().unwrap_err();
    for response in failed {
        let err = response.recv_timeout(TIMEOUT).unwrap_err();
        assert_eq!(err, RecvTimeoutError::Disconnected);
    }

    incoming.send(PING_RESPONSE).unwrap();
    sent.recv_timeout(TIMEOUT).unwrap().unwrap();
    drop(incoming);
    read_join.join().unwrap().unwrap();
}

#[test]
fn sent_request_completes_after_client_is_dropped() {
    let (incoming, incoming_rx) = channel();
    let (client, _events, read_join, write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), std::io::sink());

    let response = send_ping(&client);
    drop(client);
    write_join.join().unwrap().unwrap();

    incoming.send(PING_RESPONSE).unwrap();
    response.recv_timeout(TIMEOUT).unwrap().unwrap();
    drop(incoming);
    read_join.join().unwrap().unwrap();
}
