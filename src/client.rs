use crate::pending_request::{PendingRequest, RequestExt};
use crate::*;

/// A message sent from a client handle ([`AsyncClient`] or [`BlockingClient`]) to its worker.
#[derive(Debug)]
pub enum Command {
    /// Send one or more requests to the Electrum server.
    ///
    /// These requests are forwarded to [`RequestTracker::track_request`] to be assigned an ID and
    /// serialized.
    Request(RawOneOrMany<PendingRequest>),

    /// Set or clear the authorization token attached to requests.
    SetAuthorization(Option<AuthorizationToken>),
}

// --- Async client type aliases ---

/// The sending half of the channel used to send [`Command`]s from [`AsyncClient`] to its worker.
pub type AsyncRequestSender = futures::channel::mpsc::UnboundedSender<Command>;

/// The error returned by [`AsyncClient::send_request`] when a request fails.
///
/// This may occur if the server responds with an error, the request is canceled, or the client is shut down.
pub type AsyncRequestError = crate::request::Error<AsyncRequestSendError>;

/// The error that occurs when a [`Command`] cannot be sent into the async request channel.
///
/// This typically means the client's background task has shut down or the queue is disconnected.
pub type AsyncRequestSendError = futures::channel::mpsc::TrySendError<Command>;

/// The receiving half of the internal event stream, returned to users of [`AsyncClient`].
///
/// This yields all incoming [`Event`]s from the Electrum server, including notifications and responses.
pub type AsyncEventReceiver = futures::channel::mpsc::UnboundedReceiver<Event>;

// --- Blocking client type aliases ---

/// Channel sender for sending [`Command`]s from [`BlockingClient`] to the write thread.
pub type BlockingRequestSender = std::sync::mpsc::Sender<Command>;

/// Error returned by [`BlockingClient::send_request`] if the request fails or is canceled.
pub type BlockingRequestError = crate::request::Error<BlockingRequestSendError>;

/// Error that occurs when a [`Command`] cannot be sent to the internal request channel.
///
/// Typically indicates that the client has been shut down.
pub type BlockingRequestSendError = std::sync::mpsc::SendError<Command>;

/// Channel receiver used to receive [`Event`]s from the Electrum server.
pub type BlockingEventReceiver = std::sync::mpsc::Receiver<Event>;

/// An asynchronous Electrum client built on the [`futures`] I/O ecosystem.
///
/// This client allows sending JSON-RPC requests and receiving [`Event`]s from an Electrum server
/// over any transport that implements [`AsyncBufRead`] and [`AsyncWrite`].
///
/// To drive the client, you must poll the [`Future`] returned by [`AsyncClient::new`] or
/// `AsyncClient::new_tokio`. This worker future handles reading and writing to the transport,
/// parsing server responses, and routing them to the internal state and event stream.
///
/// Use the associated [`AsyncEventReceiver`] to receive [`Event`]s pushed by the server.
/// These may include responses to previous requests, or server-initiated notifications.
///
/// ### Constructors
/// - [`AsyncClient::new`] is runtime-agnostic and works with any `futures`-based transport.
/// - `AsyncClient::new_tokio` enables integration with `tokio`-based I/O types (requires the
///   `tokio` feature).
///
/// [`Future`]: futures::Future
/// [`Event`]: crate::Event
/// [`AsyncBufRead`]: futures::io::AsyncBufRead
/// [`AsyncWrite`]: futures::io::AsyncWrite
/// [`AsyncEventReceiver`]: crate::client::AsyncEventReceiver
#[derive(Debug, Clone)]
pub struct AsyncClient {
    tx: AsyncRequestSender,
}

impl From<AsyncRequestSender> for AsyncClient {
    fn from(tx: AsyncRequestSender) -> Self {
        Self { tx }
    }
}

impl AsyncClient {
    /// Creates a new [`AsyncClient`] using the given async reader and writer.
    ///
    /// This constructor supports any transport implementing [`futures::AsyncRead`] and
    /// [`futures::AsyncWrite`]. The client will handle request tracking, response matching, and
    /// notification delivery.
    ///
    /// # Returns
    ///
    /// A tuple of:
    /// - `AsyncClient`: the handle for sending requests.
    /// - [`AsyncEventReceiver`]: a stream of [`Event`]s emitted by the Electrum server.
    /// - A `Future`: the client worker loop. This must be polled (e.g., via `tokio::spawn`)
    ///   to drive the connection.
    ///
    /// [`AsyncEventReceiver`]: crate::client::AsyncEventReceiver
    /// [`Event`]: crate::Event
    pub fn new<R, W>(
        reader: R,
        mut writer: W,
    ) -> (
        Self,
        AsyncEventReceiver,
        impl std::future::Future<Output = std::io::Result<()>> + Send,
    )
    where
        R: futures::AsyncRead + Send + Unpin,
        W: futures::AsyncWrite + Send + Unpin,
    {
        use futures::{channel::mpsc, AsyncWriteExt, StreamExt};
        let (event_tx, event_recv) = mpsc::unbounded::<Event>();
        let (cmd_tx, mut cmd_recv) = mpsc::unbounded::<Command>();

        let mut incoming_stream =
            crate::io::ReadStreamer::new(futures::io::BufReader::new(reader)).fuse();
        let mut state = RequestTracker::new();
        let mut next_id = 0_u32;
        let mut authorization = None;

        let fut = async move {
            loop {
                futures::select! {
                    cmd_opt = cmd_recv.next() => match cmd_opt {
                        Some(Command::Request(req)) => {
                            let raw_req = state
                                .track_request(&mut next_id, req)
                                .map(|raw_req| raw_req.with_auth(authorization.clone()));
                            writer.write_all(&crate::io::encode(raw_req)).await?;
                            writer.flush().await?;
                        },
                        Some(Command::SetAuthorization(new_authorization)) => {
                            authorization = new_authorization;
                        },
                        None => break,
                    },
                    incoming_opt = incoming_stream.next() => match incoming_opt {
                        Some(incoming_res) => {
                            let event_opt = state
                                .handle_incoming(incoming_res?)
                                .map_err(std::io::Error::other)?;
                            if let Some(event) = event_opt {
                                if let Err(_err) = event_tx.unbounded_send(event) {
                                    break;
                                }
                            }
                        },
                        None => break,
                    }
                }
            }
            std::io::Result::<()>::Ok(())
        };

        (Self { tx: cmd_tx }, event_recv, fut)
    }

    /// Creates a new [`AsyncClient`] using Tokio-based I/O types.
    ///
    /// This is a convenience constructor for users of the Tokio runtime. It accepts types
    /// implementing [`tokio::io::AsyncRead`] and [`tokio::io::AsyncWrite`], wraps them in
    /// compatibility adapters, and forwards them to [`AsyncClient::new`].
    ///
    /// # Returns
    ///
    /// A tuple of:
    /// - `AsyncClient`: the handle for sending requests.
    /// - [`AsyncEventReceiver`]: a stream of [`Event`]s emitted by the Electrum server.
    /// - A `Future`: the client worker loop. This must be spawned or polled to keep the client
    ///   alive.
    ///
    /// [`AsyncEventReceiver`]: crate::client::AsyncEventReceiver
    /// [`Event`]: crate::Event
    /// [`AsyncClient::new`]: crate::AsyncClient::new
    #[cfg(feature = "tokio")]
    pub fn new_tokio<R, W>(
        reader: R,
        writer: W,
    ) -> (
        Self,
        AsyncEventReceiver,
        impl std::future::Future<Output = std::io::Result<()>> + Send,
    )
    where
        R: tokio::io::AsyncRead + Send + Unpin,
        W: tokio::io::AsyncWrite + Send + Unpin,
    {
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        Self::new(reader.compat(), writer.compat_write())
    }

    /// Close the channel.
    pub fn close(&self) {
        self.tx.close_channel();
    }

    /// Sets or clears the authorization token attached to requests.
    ///
    /// The token is attached to every request sent after this call, including each request of a
    /// batch, until it is replaced or cleared with `None`.
    ///
    /// # Errors
    ///
    /// Returns [`AsyncRequestSendError`] if the token could not be queued for the worker.
    ///
    /// [`AsyncRequestSendError`]: crate::AsyncRequestSendError
    pub fn set_authorization(
        &self,
        authorization: Option<String>,
    ) -> Result<(), AsyncRequestSendError> {
        let authorization = authorization.map(AuthorizationToken::from);
        self.tx
            .unbounded_send(Command::SetAuthorization(authorization))
    }

    /// Sends a single tracked request to the Electrum server and awaits the response.
    ///
    /// This method is for request–response style interactions where only a single result is
    /// expected.
    ///
    /// # Errors
    /// Returns [`AsyncRequestError::Dispatch`] if sending fails, or [`AsyncRequestError::Response`]
    /// if the server replies with an error. If the request is canceled before completion, returns
    /// [`AsyncRequestError::Canceled`].
    pub async fn send_request<Req>(&self, req: Req) -> Result<Req::Response, AsyncRequestError>
    where
        Req: RequestExt + Send + Sync + 'static,
        Req::Response: Send,
    {
        let mut batch = BatchRequest::new();
        let rx = batch.request_async(req);
        self.send_batch(batch)
            .map_err(AsyncRequestError::Dispatch)?;
        rx.await
            .map_err(|_| AsyncRequestError::Canceled)?
            .map_err(AsyncRequestError::Response)
    }

    /// Sends a request that is expected to result in an event-based response (e.g., a
    /// notification).
    ///
    /// Unlike [`send_request`], this method does not track or await a direct response. Instead, any
    /// resulting data will be emitted as an [`Event`] through the [`AsyncEventReceiver`] stream.
    ///
    /// This is useful for requests like `blockchain.headers.subscribe`, where the initial response
    /// and later notifications share the same structure and can be handled uniformly as events.
    ///
    /// # Errors
    ///
    /// Returns [`AsyncRequestSendError`] if the request could not be queued for sending.
    ///
    /// [`send_request`]: Self::send_request
    /// [`Event`]: crate::Event
    /// [`AsyncEventReceiver`]: crate::client::AsyncEventReceiver
    /// [`AsyncRequestSendError`]: crate::AsyncRequestSendError
    pub fn send_event_request<Req>(&self, request: Req) -> Result<(), AsyncRequestSendError>
    where
        Req: RequestExt + Send + Sync + 'static,
    {
        let mut batch = BatchRequest::new();
        batch.event_request(request);
        self.send_batch(batch)?;
        Ok(())
    }

    /// Sends a batch of requests to the Electrum server.
    ///
    /// The batch is constructed using [`BatchRequest`], which allows queuing both tracked
    /// requests (via [`BatchRequest::request`]) and event-style requests (via
    /// [`BatchRequest::event_request`]).
    ///
    /// Tracked requests use callbacks that are invoked when the server responds. Event-style
    /// requests (e.g., subscriptions) produce an initial server response delivered through the
    /// [`AsyncEventReceiver`].
    ///
    /// # Returns
    /// - `Ok(true)` if the batch was non-empty and sent successfully.
    /// - `Ok(false)` if the batch was empty and nothing was sent.
    /// - `Err` if the batch could not be sent (e.g., if the client was shut down).
    ///
    /// [`BatchRequest`]: crate::BatchRequest
    /// [`BatchRequest::request`]: crate::BatchRequest::request
    /// [`BatchRequest::event_request`]: crate::BatchRequest::event_request
    /// [`AsyncEventReceiver`]: crate::client::AsyncEventReceiver
    pub fn send_batch(&self, batch_req: BatchRequest) -> Result<bool, AsyncRequestSendError> {
        match batch_req.into_inner() {
            Some(batch) => self
                .tx
                .unbounded_send(Command::Request(batch))
                .map(|_| true),
            None => Ok(false),
        }
    }
}

/// A blocking Electrum client built on standard I/O.
///
/// This client wraps a blocking transport implementing [`std::io::Read`] and [`std::io::Write`] and
/// provides an interface for sending requests and receiving [`Event`]s synchronously.
///
/// Internally, the client spawns two threads: one for reading from the server and one for writing.
/// These threads are started via [`BlockingClient::new`] and returned as `JoinHandle`s.
///
/// Use the associated [`BlockingEventReceiver`] to receive [`Event`]s emitted by the server.
///
/// [`Event`]: crate::Event
/// [`BlockingEventReceiver`]: crate::client::BlockingEventReceiver
#[derive(Debug, Clone)]
pub struct BlockingClient {
    tx: BlockingRequestSender,
}

impl From<BlockingRequestSender> for BlockingClient {
    fn from(tx: BlockingRequestSender) -> Self {
        Self { tx }
    }
}

impl BlockingClient {
    /// Creates a new [`BlockingClient`] using standard blocking I/O types.
    ///
    /// This constructor accepts a blocking reader and writer implementing [`std::io::Read`] and
    /// [`std::io::Write`]. Internally, it spawns two threads:
    /// - one thread for reading from the server and emitting [`Event`]s,
    /// - one thread for writing requests to the server.
    ///
    /// # Returns
    ///
    /// A tuple of:
    /// - `BlockingClient`: the handle for sending requests.
    /// - [`BlockingEventReceiver`]: a channel for receiving [`Event`]s emitted by the server.
    /// - Two [`JoinHandle`]s: one for the read thread and one for the write thread. These can be
    ///   used to monitor or explicitly join the background threads if desired.
    ///
    /// [`Event`]: crate::Event
    /// [`BlockingEventReceiver`]: crate::client::BlockingEventReceiver
    /// [`JoinHandle`]: std::thread::JoinHandle
    pub fn new<R, W>(
        reader: R,
        mut writer: W,
    ) -> (
        Self,
        BlockingEventReceiver,
        std::thread::JoinHandle<std::io::Result<()>>,
        std::thread::JoinHandle<std::io::Result<()>>,
    )
    where
        R: std::io::Read + Send + 'static,
        W: std::io::Write + Send + 'static,
    {
        use std::sync::mpsc::*;
        let (event_tx, event_recv) = channel::<Event>();
        let (cmd_tx, cmd_recv) = channel::<Command>();
        let incoming_stream = crate::io::ReadStreamer::new(std::io::BufReader::new(reader));
        let read_state = std::sync::Arc::new(std::sync::Mutex::new(RequestTracker::new()));
        let write_state = std::sync::Arc::clone(&read_state);

        let read_join = std::thread::spawn(move || -> std::io::Result<()> {
            for incoming_res in incoming_stream {
                let event_opt = read_state
                    .lock()
                    .unwrap()
                    .handle_incoming(incoming_res?)
                    .map_err(std::io::Error::other)?;
                if let Some(event) = event_opt {
                    if let Err(_err) = event_tx.send(event) {
                        break;
                    }
                }
            }
            Ok(())
        });
        let write_join = std::thread::spawn(move || -> std::io::Result<()> {
            let mut next_id = 0_u32;
            let mut authorization = None;
            for cmd in cmd_recv {
                match cmd {
                    Command::Request(req) => {
                        let raw_req = write_state
                            .lock()
                            .unwrap()
                            .track_request(&mut next_id, req)
                            .map(|raw_req| raw_req.with_auth(authorization.clone()));
                        std::io::Write::write_all(&mut writer, &crate::io::encode(raw_req))?;
                        std::io::Write::flush(&mut writer)?;
                    }
                    Command::SetAuthorization(new_authorization) => {
                        authorization = new_authorization;
                    }
                }
            }
            Ok(())
        });
        (Self { tx: cmd_tx }, event_recv, read_join, write_join)
    }

    /// Sets or clears the authorization token attached to requests.
    ///
    /// The token is attached to every request sent after this call, including each request of a
    /// batch, until it is replaced or cleared with `None`.
    ///
    /// # Errors
    ///
    /// Returns [`BlockingRequestSendError`] if the token could not be queued for the write thread.
    ///
    /// [`BlockingRequestSendError`]: crate::BlockingRequestSendError
    pub fn set_authorization(
        &self,
        authorization: Option<String>,
    ) -> Result<(), BlockingRequestSendError> {
        let authorization = authorization.map(AuthorizationToken::from);
        self.tx.send(Command::SetAuthorization(authorization))
    }

    /// Sends a single tracked request to the Electrum server and waits for its response.
    ///
    /// This method blocks the current thread until the server replies. It is intended for
    /// request–response RPCs where the response should be handled synchronously.
    ///
    /// # Errors
    ///
    /// Returns [`BlockingRequestError::Dispatch`] if the request could not be sent, or
    /// [`BlockingRequestError::Response`] if the server returned an error. If the request was
    /// canceled or the client shut down, returns [`BlockingRequestError::Canceled`].
    ///
    /// [`BlockingRequestError`]: crate::BlockingRequestError
    pub fn send_request<Req>(&self, req: Req) -> Result<Req::Response, BlockingRequestError>
    where
        Req: RequestExt + Send + Sync + 'static,
        Req::Response: Send,
    {
        let mut batch = BatchRequest::new();
        let rx = batch.request_blocking(req);
        self.send_batch(batch)
            .map_err(BlockingRequestError::Dispatch)?;
        rx.recv()
            .map_err(|_| BlockingRequestError::Canceled)?
            .map_err(BlockingRequestError::Response)
    }

    /// Sends a request that is expected to result in an event-style [`Event`] (such as a
    /// notification).
    ///
    /// This method does not block or wait for a response. Instead, both the initial server response
    /// and any future notifications will be emitted through the [`BlockingEventReceiver`] stream.
    ///
    /// This is useful for subscription-style RPCs like `blockchain.headers.subscribe`, where the
    /// server immediately returns the current state and later sends updates. These can all be
    /// handled as [`Event::Notification`] or [`Event::Response`] values from the receiver.
    ///
    /// # Errors
    ///
    /// Returns [`BlockingRequestSendError`] if the request could not be queued for sending.
    ///
    /// [`Event`]: crate::Event
    /// [`BlockingEventReceiver`]: crate::client::BlockingEventReceiver
    /// [`BlockingRequestSendError`]: crate::BlockingRequestSendError
    pub fn send_event_request<Req>(&self, request: Req) -> Result<(), BlockingRequestSendError>
    where
        Req: RequestExt + Send + Sync + 'static,
    {
        let mut batch = BatchRequest::new();
        batch.event_request(request);
        self.send_batch(batch)?;
        Ok(())
    }

    /// Sends a batch of requests to the Electrum server.
    ///
    /// The batch is constructed using [`BatchRequest`], which allows queuing both tracked
    /// requests (via [`BatchRequest::request`]) and event-style requests (via
    /// [`BatchRequest::event_request`]).
    ///
    /// Tracked requests use callbacks that are invoked when the server responds. Event-style
    /// requests (e.g., subscriptions) produce an initial server response delivered through the
    /// [`BlockingEventReceiver`].
    ///
    /// # Returns
    /// - `Ok(true)` if the batch was non-empty and sent successfully.
    /// - `Ok(false)` if the batch was empty and nothing was sent.
    /// - `Err` if the batch could not be sent (e.g., if the client was shut down).
    ///
    /// [`BatchRequest`]: crate::BatchRequest
    /// [`BatchRequest::request`]: crate::BatchRequest::request
    /// [`BatchRequest::event_request`]: crate::BatchRequest::event_request
    /// [`BlockingEventReceiver`]: crate::client::BlockingEventReceiver
    pub fn send_batch(&self, batch_req: BatchRequest) -> Result<bool, BlockingRequestSendError> {
        match batch_req.into_inner() {
            Some(batch) => self.tx.send(Command::Request(batch)).map(|_| true),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AsyncClient, BlockingClient, Command};

    #[test]
    fn command_debug_redacts_auth() {
        let token = "secret-token";
        let command = Command::SetAuthorization(Some(token.into()));

        for debug in [format!("{command:?}"), format!("{command:#?}")] {
            assert!(debug.contains("<redacted>"));
            assert!(!debug.contains(token));
        }
    }

    /// Checks that the async client flushes the writer after writing a request.
    #[test]
    fn async_client_flushes_buffered_writer() {
        use futures::TryStreamExt;
        use std::future::Future;
        use std::task::{Context, Poll};

        let reader = futures::stream::pending::<std::io::Result<&[u8]>>().into_async_read();
        let mut writer = futures::io::BufWriter::new(Vec::new());
        let (client, _events, worker) = AsyncClient::new(reader, &mut writer);
        client.send_event_request(crate::request::Ping).unwrap();

        let mut worker = Box::pin(worker);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(worker.as_mut().poll(&mut cx), Poll::Pending));

        // Release the borrow so we can inspect the writer before it is dropped.
        drop(worker);
        assert!(
            writer.get_ref().ends_with(b"\n"),
            "buffered writer must be flushed after each request"
        );
    }

    /// Checks that the blocking client flushes the writer after writing a request.
    #[test]
    fn blocking_client_flushes_buffered_writer() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct ChannelWriter(mpsc::Sender<Vec<u8>>);
        impl std::io::Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.send(buf.to_vec()).unwrap();
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (tx, rx) = mpsc::channel();
        let (client, _events, read_join, write_join) =
            BlockingClient::new(std::io::empty(), std::io::BufWriter::new(ChannelWriter(tx)));
        client.send_event_request(crate::request::Ping).unwrap();

        let written = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("buffered writer must be flushed after each request");
        assert!(written.ends_with(b"\n"));

        drop(client);
        read_join.join().unwrap().unwrap();
        write_join.join().unwrap().unwrap();
    }
}
