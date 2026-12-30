use std::io::{BufRead, BufReader};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use electrum_streaming_client::{request, BatchRequest, BlockingClient, ResponseResult};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Returns the client and server ends of a local TCP connection.
fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(TIMEOUT)).unwrap();
    (stream, server)
}

/// Sends a ping without waiting for its response.
fn send_ping(client: &BlockingClient) -> Receiver<ResponseResult<()>> {
    let mut batch = BatchRequest::new();
    let response = batch.request_blocking(request::Ping);
    client.send_batch(batch).unwrap();
    response
}

/// Waits until the server has received a request.
fn receive_request(server: &TcpStream) {
    let mut line = String::new();
    BufReader::new(server).read_line(&mut line).unwrap();
}

/// Checks that the request was canceled. If it hangs instead, this fails after `TIMEOUT`.
#[track_caller]
fn assert_canceled(response: Receiver<ResponseResult<()>>) {
    let err = response.recv_timeout(TIMEOUT).unwrap_err();
    assert_eq!(err, RecvTimeoutError::Disconnected);
}

/// A failed write cancels its own request and any earlier ones still waiting for a reply.
///
/// The client can't send anything after that, so the caller has to reconnect anyway.
#[test]
fn write_error_cancels_all_pending_requests() {
    let (stream, server) = tcp_pair();
    let (client, _events, _read_join, _write_join) =
        BlockingClient::new(stream.try_clone().unwrap(), stream.try_clone().unwrap());

    let sent = send_ping(&client);
    receive_request(&server);

    // Only writes fail, so the reader keeps running.
    stream.shutdown(Shutdown::Write).unwrap();
    assert_canceled(send_ping(&client));
    assert_canceled(sent);
}

/// When the server closes the connection, a request waiting for a reply is canceled.
#[test]
fn reader_exit_cancels_pending_request() {
    let (stream, server) = tcp_pair();
    let (client, _events, _read_join, _write_join) =
        BlockingClient::new(stream.try_clone().unwrap(), stream);

    let response = send_ping(&client);
    receive_request(&server);
    drop(server);
    assert_canceled(response);
}

/// A request sent after the reader has exited is canceled instead of waiting forever.
#[test]
fn request_after_reader_exit_is_canceled() {
    // The reader exits right away because there is nothing to read.
    let (client, _events, read_join, _write_join) =
        BlockingClient::new(std::io::empty(), std::io::sink());
    read_join.join().unwrap().unwrap();
    assert_canceled(send_ping(&client));
}
