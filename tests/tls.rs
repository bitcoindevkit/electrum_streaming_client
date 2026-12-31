#![cfg(feature = "ssl")]

//! Loopback TLS tests for the blocking client.
//!
//! The PEM fixture contains a self-signed certificate and its intentionally public
//! test key. To regenerate the pair with OpenSSL, run these commands from `tests/`.
//!
//! ```sh
//! tls_fixture=tls_test_credentials.pem
//! openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out "$tls_fixture" &&
//!   openssl req -new -x509 -sha256 -days 3650 -key "$tls_fixture" -subj '/CN=localhost' \
//!     -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' \
//!     -addext 'basicConstraints=critical,CA:FALSE' >> "$tls_fixture"
//! ```

use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use electrum_streaming_client::{client::BlockingEventReceiver, BlockingClient, ConnectConfig};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const TIMEOUT: Duration = Duration::from_secs(5);
const TLS_FIXTURE: &[u8] = include_bytes!("tls_test_credentials.pem");

/// Both workers exit cleanly when the client is dropped while the peer stays open.
#[test]
fn dropping_idle_client_stops_both_workers_cleanly() {
    // Keep the peer open and silent so only our own shutdown ends the reader.
    let TlsPair {
        client,
        events: _events,
        reader,
        writer,
        server: _server,
    } = connect_blocking();

    drop(client);
    let write_result = join(writer);
    let read_result = join(reader);

    assert!(
        write_result.is_ok() && read_result.is_ok(),
        "expected clean shutdown, got writer {write_result:?}, reader {read_result:?}"
    );
}

/// Dropping the client with a partial message buffered gives the reader `UnexpectedEof`.
#[test]
fn dropping_client_mid_message_causes_unexpected_eof() {
    let TlsPair {
        client,
        events,
        reader,
        writer,
        mut server,
    } = connect_blocking();

    // One TLS record: a whole notification, then the start of the next message.
    server
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"test.unknown\",\"params\":[]}\n{\"jsonrpc\"")
        .unwrap();
    server.flush().unwrap();
    // The reader has buffered the partial message by the time the notification arrives.
    events.recv_timeout(TIMEOUT).unwrap();

    drop(client);
    join(writer).unwrap();
    assert_eq!(
        join(reader).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

/// The reader returns `UnexpectedEof` when the peer disconnects without a TLS `close_notify`.
#[test]
fn peer_close_without_close_notify_causes_unexpected_eof() {
    let TlsPair {
        client,
        reader,
        writer,
        server,
        events: _events,
    } = connect_blocking();

    drop(server);
    let read_result = join(reader);
    drop(client);
    join(writer).unwrap();

    assert_eq!(
        read_result.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

struct TlsPair {
    client: BlockingClient,
    events: BlockingEventReceiver,
    reader: JoinHandle<io::Result<()>>,
    writer: JoinHandle<io::Result<()>>,
    server: StreamOwned<ServerConnection, TcpStream>,
}

fn connect_blocking() -> TlsPair {
    let (url, server) = start_server();
    let config = ConnectConfig::builder()
        .validate_domain(false)
        .timeout(Some(TIMEOUT))
        .build();
    let (client, events, reader, writer) = BlockingClient::connect(&url, &config).unwrap();
    TlsPair {
        client,
        events,
        reader,
        writer,
        server: join(server),
    }
}

fn start_server() -> (String, JoinHandle<StreamOwned<ServerConnection, TcpStream>>) {
    let cert = CertificateDer::from_pem_slice(TLS_FIXTURE).unwrap();
    let key = PrivatePkcs8KeyDer::from_pem_slice(TLS_FIXTURE).unwrap();
    let server_config = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key.into())
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut conn = ServerConnection::new(Arc::new(server_config)).unwrap();
        conn.complete_io(&mut socket).unwrap();
        StreamOwned::new(conn, socket)
    });

    (format!("ssl://{addr}"), server)
}

/// Joins with a timeout so a stuck worker fails at the call site instead of hanging the test.
#[track_caller]
fn join<T>(worker: JoinHandle<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    while !worker.is_finished() {
        assert!(Instant::now() < deadline, "thread did not exit in time");
        thread::sleep(Duration::from_millis(10));
    }
    worker.join().unwrap()
}
