use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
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

/// Runs a closure when dropped.
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Sends a ping whose callback runs `on_drop` when dropped.
fn send_ping_with_on_drop(client: &BlockingClient, on_drop: impl FnMut() + Send + Sync + 'static) {
    let on_drop = OnDrop(on_drop);
    let mut batch = BatchRequest::new();
    batch.request(request::Ping, move |_| drop(on_drop));
    client.send_batch(batch).unwrap();
}

/// Sends a ping whose callback sends another when dropped, and returns the second one's result.
fn send_ping_on_drop(client: &BlockingClient) -> Receiver<Result<(), BlockingRequestError>> {
    let (result_tx, result) = channel();
    let client_clone = client.clone();
    send_ping_with_on_drop(client, move || {
        let _ = result_tx.send(client_clone.send_request(request::Ping));
    });
    result
}

#[test]
fn write_error_cancels_only_failed_batch() {
    let (incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, _events, _read_join, write_join) =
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
}

#[test]
fn sent_request_completes_after_client_is_dropped() {
    let (incoming, incoming_rx) = channel();
    let (client, _events, _read_join, write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), std::io::sink());

    let response = send_ping(&client);
    drop(client);
    write_join.join().unwrap().unwrap();

    incoming.send(PING_RESPONSE).unwrap();
    response.recv_timeout(TIMEOUT).unwrap().unwrap();
}

/// The writer must release both the tracker lock and its reference before dropping callbacks.
#[test]
fn canceled_callback_can_wait_for_earlier_request() {
    let (incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, _events, _read_join, _write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

    let earlier = Mutex::new(send_ping(&client));
    writes.recv_timeout(TIMEOUT).unwrap();
    writes.recv_timeout(TIMEOUT).unwrap();

    drop(writes);
    let (started_tx, started) = channel();
    let (result_tx, result) = channel();
    send_ping_with_on_drop(&client, move || {
        let _ = started_tx.send(());
        let _ = result_tx.send(earlier.lock().unwrap().recv());
    });
    started.recv_timeout(TIMEOUT).unwrap();
    drop(incoming);
    result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
}

#[test]
fn callback_canceled_by_write_error_can_send_request() {
    let (_incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, _events, _read_join, _write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

    drop(writes);
    let result = send_ping_on_drop(&client);
    result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
}

#[test]
fn callback_canceled_after_reader_exit_can_send_request() {
    // The first request also stops the writer, so each check needs its own client.
    let client_after_reader_exit = || {
        let (client, _events, read_join, _write_join) =
            BlockingClient::new(std::io::empty(), std::io::sink());
        read_join.join().unwrap().unwrap();
        client
    };

    let client = client_after_reader_exit();
    let (result_tx, result) = channel();
    std::thread::spawn(move || result_tx.send(client.send_request(request::Ping)));
    let err = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(matches!(err, BlockingRequestError::Canceled), "{err:?}");

    let result = send_ping_on_drop(&client_after_reader_exit());
    result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
}

/// The large batch keeps the writer registering requests while the reader exits, which leaves the
/// writer to drop them. Repeats because the reader may still exit too early.
#[test]
fn callback_can_send_request_if_reader_exits_during_registration() {
    for _ in 0..5 {
        let (incoming, incoming_rx) = channel();
        let (writes_tx, writes) = sync_channel(0);
        let (client, _events, _read_join, _write_join) =
            BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

        let result = send_ping_on_drop(&client);
        writes.recv_timeout(TIMEOUT).unwrap();
        let mut batch = BatchRequest::new();
        for _ in 0..50_000 {
            batch.event_request(request::Ping);
        }
        client.send_batch(batch).unwrap();
        writes.recv_timeout(TIMEOUT).unwrap();
        drop(incoming);
        drop(writes);
        result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    }
}

/// Uses a read error rather than EOF, so that the reader returns early.
#[test]
fn reader_exit_closes_events_then_cancels_request_being_written() {
    let (incoming, incoming_rx) = channel();
    let (writes_tx, writes) = sync_channel(0);
    let (client, events, _read_join, _write_join) =
        BlockingClient::new(ChannelReader(incoming_rx), PausingWriter(writes_tx));

    let events = Mutex::new(events);
    let (result_tx, result) = channel();
    send_ping_with_on_drop(&client, move || {
        let _ = result_tx.send(events.lock().unwrap().recv());
    });
    writes.recv_timeout(TIMEOUT).unwrap();
    incoming.send(b"invalid\n").unwrap();
    result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
}
