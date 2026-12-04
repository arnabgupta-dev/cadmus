//! Accepting connections: how many the server holds at once, and how long each may wait for a
//! request. A client that opens connections and then sends nothing, or sends its headers a
//! byte at a time, would otherwise keep them, and enough of them leave no room for anyone
//! else.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tower::Service;

/// Limits on the connections the server holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Most connections open at once.
    pub(crate) max: u32,
    /// How long a new connection may take to send its first request's headers.
    pub(crate) header_timeout: Option<Duration>,
    /// How long a connection may wait for each later request's headers, idle time included.
    pub(crate) idle_timeout: Option<Duration>,
    /// How long shutting down waits for requests in progress before closing their
    /// connections anyway.
    pub(crate) shutdown_timeout: Option<Duration>,
}

/// How often the log says that the connection limit was reached, at most.
const FULL_WARNING_EVERY: Duration = Duration::from_secs(60);

/// At the connection limit, how long a connection must have sat without a request in progress
/// before it is closed to make room. A client between two requests on a kept-alive connection
/// is idle for far less; closing its connection just as it sends the next request would fail
/// that request.
const IDLE_ENOUGH: Duration = Duration::from_millis(500);

/// While the server is full, how often it looks again for connections idle enough to close.
const FULL_RECHECK: Duration = Duration::from_millis(100);

/// What the server asks of its connections.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Close {
    /// Nothing yet.
    No,
    /// The server is full: close if idle for [`IDLE_ENOUGH`]. Sent again while it stays full.
    IfIdle,
    /// Shutting down: close once the request in progress, if any, is answered.
    All,
}

/// Serves `router` on `listener` until `shutdown` finishes, then waits for the requests in
/// progress, for at most `limits.shutdown_timeout`; connections still open then are closed.
///
/// At the connection limit, connections that have had no request in progress for a moment,
/// such as ones kept open for later requests or ones that never finish sending one, are closed
/// so that they do not keep new clients out. Busy connections are left alone: if every
/// connection is busy, new clients wait to be accepted, rather than anyone's request failing.
/// Handlers see each connection's address as `ConnectInfo<SocketAddr>`.
pub(crate) async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let permits = Arc::new(Semaphore::new(limits.max as usize));
    let (close, _) = watch::channel(Close::No);
    // A change closes every connection at once, whatever it is doing.
    let (kill, _) = watch::channel(());
    let mut shutdown = pin!(shutdown);
    let mut warned: Option<Instant> = None;
    'accept: loop {
        let permit = match Arc::clone(&permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                if warned.is_none_or(|at| at.elapsed() >= FULL_WARNING_EVERY) {
                    tracing::warn!(
                        max_connections = limits.max,
                        "connection limit reached: closing idle connections to make room"
                    );
                    warned = Some(Instant::now());
                }
                // Ask again and again: connections busy now may be idle a moment later.
                let mut recheck = tokio::time::interval(FULL_RECHECK);
                loop {
                    tokio::select! {
                        permit = Arc::clone(&permits).acquire_owned() => match permit {
                            Ok(permit) => break permit,
                            // Never closed.
                            Err(_) => break 'accept,
                        },
                        _ = recheck.tick() => {
                            close.send_replace(Close::IfIdle);
                        }
                        () = &mut shutdown => break 'accept,
                    }
                }
            }
        };
        let (stream, address) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    accept_failed(&error).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        tokio::spawn(connection(
            stream,
            address,
            router.clone(),
            limits,
            close.subscribe(),
            kill.subscribe(),
            permit,
        ));
    }
    drop(listener);
    close.send_replace(Close::All);
    // Each connection holds a permit until it closes: all of them back means all are done.
    let all_closed = permits.acquire_many(limits.max);
    let Some(deadline) = limits.shutdown_timeout else {
        let _ = all_closed.await;
        return;
    };
    if tokio::time::timeout(deadline, all_closed).await.is_err() {
        let open = limits.max as usize - permits.available_permits();
        tracing::warn!(
            connections = open,
            shutdown_timeout_secs = deadline.as_secs_f32(),
            "requests still in progress at the shutdown deadline: closing their connections"
        );
        kill.send_replace(());
        // Closing is immediate; this only lets the connection tasks see it.
        let _ =
            tokio::time::timeout(Duration::from_secs(1), permits.acquire_many(limits.max)).await;
    }
}

/// Open files kept for everything but client connections: the database pool, uploads, logs.
const OTHER_FILES: u64 = 256;

/// How many of `wanted` connections fit in this process's open-file limit, once it is raised
/// as far as the system allows: Linux and macOS start most processes at 256 or 1024 files,
/// with a ceiling far above. Fewer than `wanted` only where the ceiling is lower, with a
/// warning.
pub(crate) fn fit_connections(wanted: u32) -> u32 {
    #[cfg(unix)]
    {
        let Some(files) = raise_file_limit(u64::from(wanted) + OTHER_FILES) else {
            return wanted;
        };
        let fit = connections_within(wanted, files);
        if fit < wanted {
            tracing::warn!(
                max_connections = wanted,
                open_file_limit = files,
                serving = fit,
                "the open-file limit leaves room for fewer connections than \
                 server.max_connections: raise it (ulimit -n, or LimitNOFILE for systemd)"
            );
        }
        fit
    }
    #[cfg(not(unix))]
    {
        wanted
    }
}

/// Raises the soft open-file limit to `needed`, or as near as the hard limit allows, and
/// returns the limit now in force; `None` if it cannot be read.
#[cfg(unix)]
fn raise_file_limit(needed: u64) -> Option<u64> {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).ok()?;
    if soft >= needed {
        return Some(soft);
    }
    // macOS refuses more than 10240 (OPEN_MAX) whatever the hard limit says.
    for target in [needed.min(hard), needed.min(hard).min(10_240)] {
        if target > soft && setrlimit(Resource::RLIMIT_NOFILE, target, hard).is_ok() {
            return Some(target);
        }
    }
    Some(soft)
}

/// How many of `wanted` connections fit beside the other files in a limit of `files`: half
/// of a small limit is kept for the rest.
fn connections_within(wanted: u32, files: u64) -> u32 {
    let room = files.saturating_sub(OTHER_FILES.min(files / 2));
    u32::try_from(room)
        .unwrap_or(u32::MAX)
        .clamp(1, wanted.max(1))
}

/// How many new connections the kernel holds for `serve` to accept. The standard library's
/// 128 fills in a moment under a burst, or while `serve` is at its connection limit; past
/// it, new connections are dropped and their clients wait a second or more to try again.
/// The kernel lowers it to `net.core.somaxconn` (4096 by default on Linux).
const BACKLOG: u32 = 4096;

/// Listens on `address` (`host:port`), with room for [`BACKLOG`] connections not yet
/// accepted.
///
/// # Errors
/// The last error binding, or one for an address that resolves to nothing.
pub(crate) async fn listen(address: &str) -> std::io::Result<TcpListener> {
    let mut last = None;
    for address in tokio::net::lookup_host(address).await? {
        let socket = if address.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        // As the standard library does, so a restarted server can bind again at once.
        #[cfg(not(windows))]
        socket.set_reuseaddr(true)?;
        match socket.bind(address).and_then(|()| socket.listen(BACKLOG)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("`{address}` names no address to listen on"),
        )
    }))
}

/// What a connection is doing, as its requests come and go.
struct Activity {
    /// When the connection opened.
    opened: Instant,
    /// Requests in progress (more than one only with HTTP/2).
    busy: AtomicU32,
    /// Requests seen so far.
    requests: AtomicU64,
    /// When the last request in progress was answered, in milliseconds since `opened`.
    last_done_ms: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self {
            opened: Instant::now(),
            busy: AtomicU32::new(0),
            requests: AtomicU64::new(0),
            last_done_ms: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.opened.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Whether no request is in progress and none was for [`IDLE_ENOUGH`].
    fn idle_enough(&self) -> bool {
        let idle_ms = self
            .now_ms()
            .saturating_sub(self.last_done_ms.load(Ordering::Acquire));
        self.busy.load(Ordering::Acquire) == 0 && u128::from(idle_ms) >= IDLE_ENOUGH.as_millis()
    }
}

/// Marks a request in progress until dropped, when the response is ready.
struct InProgress(Arc<Activity>);

impl InProgress {
    fn start(activity: &Arc<Activity>) -> Self {
        activity.requests.fetch_add(1, Ordering::AcqRel);
        activity.busy.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(activity))
    }
}

impl Drop for InProgress {
    fn drop(&mut self) {
        self.0
            .last_done_ms
            .store(self.0.now_ms(), Ordering::Release);
        self.0.busy.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serves one connection, holding `permit` until it closes.
async fn connection(
    stream: TcpStream,
    address: SocketAddr,
    router: Router,
    limits: Limits,
    mut close: watch::Receiver<Close>,
    mut kill: watch::Receiver<()>,
    permit: OwnedSemaphorePermit,
) {
    let activity = Arc::new(Activity::new());
    let service = {
        let activity = Arc::clone(&activity);
        hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
            let in_progress = InProgress::start(&activity);
            let mut request = request.map(Body::new);
            request.extensions_mut().insert(ConnectInfo(address));
            // A router is always ready, so it can be called without waiting.
            let mut router = router.clone();
            async move {
                let response = router.call(request).await.unwrap_or_else(|e| match e {});
                drop(in_progress);
                Ok::<_, Infallible>(response)
            }
        })
    };

    let mut builder = Builder::new(TokioExecutor::new());
    // hyper times the wait for every request's headers, idle time included, given a timer;
    // with a timer and no setting it would use 30 seconds of its own.
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.idle_timeout);
    // For WebSockets over HTTP/2.
    builder.http2().enable_connect_protocol();

    let mut conn = pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));
    let mut first_request = pin!(async {
        match limits.header_timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    });
    let mut closing = false;
    loop {
        tokio::select! {
            result = conn.as_mut() => {
                if let Err(error) = result {
                    tracing::debug!(%address, %error, "connection ended with an error");
                }
                break;
            }
            _ = close.changed(), if !closing => {
                match *close.borrow_and_update() {
                    Close::All => {
                        closing = true;
                        conn.as_mut().graceful_shutdown();
                    }
                    // Dropped, not shut down gracefully: hyper would wait for headers that
                    // have started to arrive, and a client sending them a byte at a time
                    // would keep its place until the header time limit. Nothing is lost:
                    // no request is in progress.
                    Close::IfIdle if activity.idle_enough() => {
                        tracing::debug!(%address, "idle connection closed to make room");
                        break;
                    }
                    Close::IfIdle | Close::No => {}
                }
            }
            _ = kill.changed() => {
                tracing::debug!(%address, "connection closed at the shutdown deadline");
                break;
            }
            () = &mut first_request, if activity.requests.load(Ordering::Acquire) == 0 => {
                // The headers may have arrived just now.
                if activity.requests.load(Ordering::Acquire) == 0 {
                    tracing::debug!(%address, "no request in time: connection closed");
                    break;
                }
            }
        }
    }
    drop(permit);
}

/// Handles a failed `accept`. The ones caused by a single client are nothing to wait on; the
/// others, such as running out of file descriptors, usually pass once connections close.
async fn accept_failed(error: &std::io::Error) {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(%error, "cannot accept connections; trying again in a second");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REQUEST: &[u8] = b"GET /hello HTTP/1.1\r\nhost: test\r\n\r\n";

    fn router() -> Router {
        Router::new()
            .route("/hello", get(|| async { "hello" }))
            .route(
                "/who",
                get(|ConnectInfo(address): ConnectInfo<SocketAddr>| async move {
                    address.ip().to_string()
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    "finally"
                }),
            )
            .route(
                "/stuck",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    "never"
                }),
            )
    }

    /// Serves on a free port; sending on the returned channel shuts the server down, and the
    /// handle finishes when it has.
    async fn start(
        limits: Limits,
    ) -> (
        SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, router(), limits, async {
            let _ = stopped.await;
        }));
        (address, stop, server)
    }

    fn limits(max: u32, header_ms: u64, idle_ms: u64) -> Limits {
        Limits {
            max,
            header_timeout: Some(Duration::from_millis(header_ms)),
            idle_timeout: Some(Duration::from_millis(idle_ms)),
            shutdown_timeout: Some(Duration::from_secs(5)),
        }
    }

    /// Reads one response; `None` if the server closed the connection first.
    async fn response(stream: &mut TcpStream) -> Option<String> {
        let mut buffer = vec![0; 4096];
        let mut text = String::new();
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                .await
                .expect("the server neither answered nor closed the connection")
                .ok()?;
            if read == 0 {
                return None;
            }
            text.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                if body.len() >= length {
                    return Some(text);
                }
            }
        }
    }

    /// Whether the server has closed `stream`, waiting up to `within`.
    async fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
        let mut byte = [0; 1];
        matches!(
            tokio::time::timeout(within, stream.read(&mut byte)).await,
            Ok(Ok(0) | Err(_))
        )
    }

    #[tokio::test]
    async fn headers_sent_too_slowly_lose_the_connection() {
        let (address, _stop, _server) = start(limits(10, 200, 5_000)).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /hello HTTP/1.1\r\nhost: te")
            .await
            .unwrap();
        assert!(closed_within(&mut stream, Duration::from_secs(2)).await);

        // Saying nothing at all is no different.
        let mut silent = TcpStream::connect(address).await.unwrap();
        assert!(closed_within(&mut silent, Duration::from_secs(2)).await);

        // Prompt clients are answered.
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(REQUEST).await.unwrap();
        assert!(response(&mut stream).await.unwrap().ends_with("hello"));
    }

    #[tokio::test]
    async fn kept_alive_connections_wait_for_the_idle_timeout_not_the_header_one() {
        let (address, _stop, _server) = start(limits(10, 200, 800)).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(REQUEST).await.unwrap();
        assert!(response(&mut stream).await.unwrap().ends_with("hello"));

        // Past the time allowed for the first request, the connection is still there.
        tokio::time::sleep(Duration::from_millis(400)).await;
        stream.write_all(REQUEST).await.unwrap();
        assert!(response(&mut stream).await.unwrap().ends_with("hello"));

        // Idle for longer than the idle timeout, it is closed.
        assert!(closed_within(&mut stream, Duration::from_secs(3)).await);
    }

    #[tokio::test]
    async fn at_the_limit_idle_connections_make_room_for_new_clients() {
        // Timeouts far longer than the test, so only the limit can free a place.
        let (address, _stop, _server) = start(limits(2, 60_000, 60_000)).await;

        // One connection kept alive after a request, one that never sends anything.
        let mut kept = TcpStream::connect(address).await.unwrap();
        kept.write_all(REQUEST).await.unwrap();
        assert!(response(&mut kept).await.is_some());
        let mut silent = TcpStream::connect(address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut newcomer = TcpStream::connect(address).await.unwrap();
        newcomer.write_all(REQUEST).await.unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(2), response(&mut newcomer)).await;
        assert!(
            answered
                .expect("the new client was kept waiting")
                .unwrap()
                .ends_with("hello")
        );
        assert!(closed_within(&mut kept, Duration::from_secs(1)).await);
        assert!(closed_within(&mut silent, Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn at_the_limit_busy_and_just_used_connections_stay_open() {
        let (address, _stop, _server) = start(limits(3, 60_000, 60_000)).await;

        // One idle for longer than a moment, one in the middle of a request, one answered
        // just now.
        let mut idle = TcpStream::connect(address).await.unwrap();
        idle.write_all(REQUEST).await.unwrap();
        assert!(response(&mut idle).await.is_some());
        tokio::time::sleep(IDLE_ENOUGH + Duration::from_millis(200)).await;
        let mut busy = TcpStream::connect(address).await.unwrap();
        busy.write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        let mut recent = TcpStream::connect(address).await.unwrap();
        recent.write_all(REQUEST).await.unwrap();
        assert!(response(&mut recent).await.is_some());

        let mut newcomer = TcpStream::connect(address).await.unwrap();
        newcomer.write_all(REQUEST).await.unwrap();
        assert!(response(&mut newcomer).await.unwrap().ends_with("hello"));

        // The idle one made room; the busy one is answered and the recent one still serves.
        assert!(closed_within(&mut idle, Duration::from_secs(1)).await);
        assert!(response(&mut busy).await.unwrap().ends_with("finally"));
        recent.write_all(REQUEST).await.unwrap();
        assert!(response(&mut recent).await.unwrap().ends_with("hello"));
    }

    #[tokio::test]
    async fn at_the_limit_headers_that_never_end_make_room() {
        let (address, _stop, _server) = start(limits(2, 60_000, 60_000)).await;
        let mut slow = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream
                .write_all(b"GET /hello HTTP/1.1\r\nhost: test\r\nx-slow: ")
                .await
                .unwrap();
            slow.push(stream);
        }
        tokio::time::sleep(IDLE_ENOUGH + Duration::from_millis(100)).await;

        let mut newcomer = TcpStream::connect(address).await.unwrap();
        newcomer.write_all(REQUEST).await.unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(2), response(&mut newcomer)).await;
        assert!(
            answered
                .expect("answered in time")
                .unwrap()
                .ends_with("hello")
        );
        for stream in &mut slow {
            assert!(closed_within(stream, Duration::from_secs(1)).await);
        }
    }

    #[tokio::test]
    async fn at_the_limit_with_every_connection_busy_new_clients_wait() {
        let (address, _stop, _server) = start(limits(1, 60_000, 60_000)).await;
        let mut busy = TcpStream::connect(address).await.unwrap();
        busy.write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The newcomer is answered once the busy connection has finished and sat idle, and
        // the busy request is not cut off for it.
        let mut newcomer = TcpStream::connect(address).await.unwrap();
        newcomer.write_all(REQUEST).await.unwrap();
        assert!(response(&mut busy).await.unwrap().ends_with("finally"));
        assert!(response(&mut newcomer).await.unwrap().ends_with("hello"));
    }

    // Other systems keep their own, often smaller, limit on the queue.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_kernel_holds_hundreds_of_connections_not_yet_accepted() {
        let listener = listen("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // None accepted: past the standard library's queue of 128, connecting would hang.
        let connecting = (0..300).map(|_| TcpStream::connect(address));
        let connected = tokio::time::timeout(
            Duration::from_secs(5),
            futures_util::future::join_all(connecting),
        )
        .await
        .expect("every connection is queued");
        assert!(connected.iter().all(Result::is_ok));
    }

    #[tokio::test]
    async fn listening_on_an_address_that_names_nothing_fails() {
        assert!(listen("no-such-host.invalid:3000").await.is_err());
        assert!(listen("not an address").await.is_err());
    }

    #[test]
    fn connections_fit_beside_the_other_open_files() {
        assert_eq!(connections_within(10_000, 524_288), 10_000);
        assert_eq!(connections_within(10_000, 10_256), 10_000);
        assert_eq!(connections_within(10_000, 10_240), 9_984);
        // A small limit that could not be raised: half for connections.
        assert_eq!(connections_within(10_000, 1024), 768);
        assert_eq!(connections_within(10_000, 256), 128);
        assert_eq!(connections_within(10_000, 0), 1);
        assert_eq!(connections_within(50, 1024), 50);
    }

    #[cfg(unix)]
    #[test]
    fn the_open_file_limit_is_raised_to_fit() {
        use nix::sys::resource::{Resource, getrlimit};
        let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        let wanted = 2_000;
        let fit = fit_connections(wanted);
        let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        if hard >= u64::from(wanted) + OTHER_FILES {
            assert_eq!(fit, wanted);
            assert!(soft >= u64::from(wanted) + OTHER_FILES);
        } else {
            assert!(fit < wanted);
        }
    }

    #[tokio::test]
    async fn handlers_see_the_client_address() {
        let (address, _stop, _server) = start(limits(10, 1_000, 1_000)).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /who HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        assert!(response(&mut stream).await.unwrap().ends_with("127.0.0.1"));
    }

    #[tokio::test]
    async fn shutting_down_finishes_requests_in_progress() {
        let (address, stop, server) = start(limits(10, 1_000, 1_000)).await;
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();

        assert!(response(&mut stream).await.unwrap().ends_with("finally"));
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the server did not stop after its last request")
            .unwrap();
        assert!(TcpStream::connect(address).await.is_err());
    }

    #[tokio::test]
    async fn shutting_down_closes_what_is_left_at_the_deadline() {
        let mut limits = limits(10, 1_000, 1_000);
        limits.shutdown_timeout = Some(Duration::from_millis(300));
        let (address, stop, server) = start(limits).await;
        let mut stuck = TcpStream::connect(address).await.unwrap();
        stuck
            .write_all(b"GET /stuck HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("the server stopped at its deadline")
            .unwrap();
        // The stuck request's connection is closed, without an answer.
        assert!(response(&mut stuck).await.is_none());
    }
}
