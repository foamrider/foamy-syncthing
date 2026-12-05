//! A small blocking HTTP/1.1 client for one Syncthing GUI endpoint, with the
//! bounds of Syncshell's Go `http.Transport`: 3 s to connect, 4 s for the
//! TLS handshake, 8 s from the request to the response headers, an overall
//! per-request deadline, at most two idle keep-alive connections (dropped
//! after 45 s), no proxy, no compression, and a cap on the body. Redirects
//! are the caller's business (see `client.rs`).
//!
//! The bounds are absolute, like Go's timers: every socket read and write,
//! including rustls's own, goes through `foamy_helper::net::DeadlineStream`,
//! whose deadline is the phase's (handshake, headers, or the whole request),
//! so a peer that trickles bytes can't stretch a phase past its bound. The
//! connect itself is bounded too: TCP by `connect_timeout`, a Unix socket by
//! a nonblocking connect (`connect_unix`), since a blocking one waits for as
//! long as the listener's backlog stays full, and a host name's lookup by
//! the same dial deadline (`resolve`), since the resolver has its own
//! timeouts and can't be interrupted.
//!
//! A plain-HTTP transport can carry a listener check (`listener.rs`). A
//! TCP connection is used only when it stays on this host and the
//! listening sockets that could take it passed the check both before the
//! connect and after it, the same sockets both times; a Unix-socket
//! connection only when its peer credentials pass. Nothing is written on a
//! connection without that proof, so no request (and no API key) reaches
//! an unverified listener; keep-alive reuse stays on proven connections.
//! The proof holds for one generation: a new verified owner, or a dial
//! that fails the check, retires every connection of the earlier one, and
//! the generation is compared under its lock as the request is written.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use foamy_helper::net::{DeadlineStream, TimeoutStream, is_deadline};

use super::{discovery::EndpointPaths, listener, systemd::EndpointDaemon};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(8);
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_IDLE: usize = 2;
/// Non-GET requests reuse only a connection this fresh, so a mutation never
/// races a server closing an idle connection.
const FRESH_FOR_MUTATIONS: Duration = Duration::from_secs(2);
const MAX_HEADER_BYTES: usize = 1 << 20;
/// All trailer lines of a chunked body together.
const MAX_TRAILER_BYTES: usize = 8 << 10;
/// Chunk size lines beyond what their data justifies, counted as Go's
/// net/http counts them.
const MAX_CHUNK_OVERHEAD: usize = 16 << 10;
/// Name lookups in flight at once. A lookup the dial stopped waiting for
/// runs on until the resolver gives up (musl: at most 60 s); past this many,
/// a dial times out without starting another.
const MAX_LOOKUPS: usize = 8;
/// At most this many addresses of a name are dialed.
const MAX_ADDRESSES: usize = 8;

/// Where the endpoint is.
#[derive(Clone, Debug)]
pub enum Address {
    /// `host:port` as dialled (an IPv6 host without brackets).
    Tcp { host: String, port: u16 },
    /// The socket's path, as bytes (a decoded `unix://` URL path need not be
    /// UTF-8; it never holds a NUL).
    Unix(OsString),
}

/// Why a request failed, as Syncshell classified it.
#[derive(Debug)]
pub enum Failure {
    /// Handshake or certificate verification (Go: an error mentioning TLS).
    Tls,
    /// This CPU can't run the TLS cryptography (checked before connecting).
    TlsUnsupported,
    /// The deadline passed (dial, headers or body).
    Timeout,
    /// The host name did not resolve.
    Dns,
    /// The peer supplied invalid HTTP framing.
    Malformed,
    /// The connection failed (for example, refused or reset).
    Connection,
    /// The listener failed the listener check; nothing was sent.
    Unverified,
    /// Nothing was sent: the connection's proof went stale (a new
    /// generation, or a change of form between its two checks). `request`
    /// dials again, and reports a second one as `Unverified`.
    Stale,
}

pub struct Response {
    pub status: u16,
    /// `Location`, for redirects.
    pub location: Option<String>,
    /// The body, at most `max_body` bytes; `None` when it was longer.
    pub body: Option<Vec<u8>>,
}

struct LocalEndpoint {
    paths: EndpointPaths,
    last_default: Mutex<Option<Arc<EndpointDaemon>>>,
}

impl LocalEndpoint {
    fn daemon(&self, deadline: Instant) -> Option<Arc<EndpointDaemon>> {
        let previous = self
            .last_default
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let daemon = Arc::new(EndpointDaemon::find(
            &self.paths,
            previous.as_deref(),
            deadline,
        )?);
        if daemon.resolved_default() {
            *self.last_default.lock().unwrap_or_else(|e| e.into_inner()) = Some(daemon.clone());
        }
        Some(daemon)
    }
}

pub struct Transport {
    address: Address,
    host_header: String,
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
    /// Checked before any handshake (Graviola needs these instructions).
    tls_usable: bool,
    /// Plain HTTP only: who may listen on the endpoint.
    listeners: Option<Arc<listener::Check>>,
    local_endpoint: Option<LocalEndpoint>,
    /// The listener check's generation: a connection of an earlier one is
    /// not written to again (`verified_owner`, `retire`). Lock order:
    /// `generation`, then `idle`.
    generation: RwLock<u64>,
    idle: Mutex<Vec<(Instant, Connection)>>,
    /// A step run once before the next write, in tests.
    #[cfg(test)]
    before_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

enum Socket {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl TimeoutStream for Socket {
    fn set_read_limit(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Socket::Tcp(s) => s.set_read_timeout(timeout),
            Socket::Unix(s) => s.set_read_timeout(timeout),
        }
    }
    fn set_write_limit(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Socket::Tcp(s) => s.set_write_timeout(timeout),
            Socket::Unix(s) => s.set_write_timeout(timeout),
        }
    }
}

/// A socket whose every read and write ends by the current phase's deadline.
type Timed = DeadlineStream<Socket>;

impl Socket {
    /// True when the peer closed or sent something while the connection
    /// sat idle (either way it can't carry the next request).
    fn stale(&self) -> bool {
        use std::os::fd::AsFd;
        let fd = match self {
            Socket::Tcp(s) => s.as_fd(),
            Socket::Unix(s) => s.as_fd(),
        };
        let mut fds = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        let zero = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        !matches!(rustix::event::poll(&mut fds, Some(&zero)), Ok(0))
    }

    fn shutdown(&self) {
        let _ = match self {
            Socket::Tcp(s) => s.shutdown(Shutdown::Both),
            Socket::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(s) => s.read(buf),
            Socket::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(s) => s.write(buf),
            Socket::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Socket::Tcp(s) => s.flush(),
            Socket::Unix(s) => s.flush(),
        }
    }
}

enum Stream {
    Plain(Timed),
    Tls(Box<StreamOwned<ClientConnection, Timed>>),
}

impl Stream {
    fn socket(&self) -> &Socket {
        match self {
            Stream::Plain(s) => s.get_ref(),
            Stream::Tls(s) => s.sock.get_ref(),
        }
    }

    /// Bounds all I/O from now on (TLS records included) by `deadline`.
    fn set_deadline(&mut self, deadline: Instant) {
        match self {
            Stream::Plain(s) => s.set_deadline(deadline),
            Stream::Tls(s) => s.sock.set_deadline(deadline),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

struct Connection {
    reader: BufReader<Stream>,
    /// `Transport::generation` when the connection was dialed.
    generation: u64,
    daemon: Option<Arc<EndpointDaemon>>,
    socket_fds: Vec<(u32, u64)>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.get_ref().socket().shutdown();
    }
}

fn io_failure(error: &io::Error) -> Failure {
    if is_deadline(error) {
        return Failure::Timeout;
    }
    // A TLS alert or record error surfaces from rustls as InvalidData.
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<rustls::Error>())
    {
        return Failure::Tls;
    }
    if error.kind() == io::ErrorKind::InvalidData {
        return Failure::Malformed;
    }
    Failure::Connection
}

/// A blocking name lookup (`getaddrinfo` behind `ToSocketAddrs`).
type Lookup = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

fn system_lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    (host, port).to_socket_addrs().map(Iterator::collect)
}

static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// One slot of `MAX_LOOKUPS`, given back when the lookup ends.
struct LookupSlot;

impl LookupSlot {
    fn take() -> Option<LookupSlot> {
        LOOKUPS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_LOOKUPS).then_some(n + 1)
            })
            .ok()
            .map(|_| LookupSlot)
    }
}

impl Drop for LookupSlot {
    fn drop(&mut self) {
        LOOKUPS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The addresses to dial for `host`, by `deadline` (Go's `net.Dialer`
/// bounds the lookup by its Timeout too, and a lookup cut off there is a
/// timeout). An IP literal needs no lookup, as in Go. Anything else,
/// `localhost` included (Go has no shortcut for it either), is resolved on
/// a short-lived thread, because `getaddrinfo` can't be interrupted and
/// keeps to the resolver's own timeouts; at the deadline the dial stops
/// waiting and the thread ends whenever the resolver returns.
fn resolve(
    host: &str,
    port: u16,
    deadline: Instant,
    lookup: Lookup,
) -> Result<Vec<SocketAddr>, Failure> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Timeout);
    }
    // Every slot taken means lookups are piling up behind a resolver that
    // isn't answering, so this one would time out as well.
    let slot = LookupSlot::take().ok_or(Failure::Timeout)?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let name = host.to_string();
    std::thread::Builder::new()
        .name("lookup".into())
        .spawn(move || {
            let answer = lookup(&name, port);
            drop(slot);
            let _ = sender.send(answer);
        })
        .map_err(|_| Failure::Connection)?;
    match receiver.recv_timeout(left) {
        // The dial tries them in order; the rest would only add connects.
        Ok(Ok(mut addresses)) if !addresses.is_empty() => {
            addresses.truncate(MAX_ADDRESSES);
            Ok(addresses)
        }
        Ok(_) | Err(RecvTimeoutError::Disconnected) => Err(Failure::Dns),
        Err(RecvTimeoutError::Timeout) => Err(Failure::Timeout),
    }
}

/// How often a Unix connect retries while the listener's backlog is full.
const UNIX_RETRY: Duration = Duration::from_millis(10);

/// Connects to a Unix stream socket by `deadline` (Go: `net.Dialer.Timeout`;
/// a passed deadline is a timeout, as in Go). The socket is nonblocking
/// while it connects and blocking afterwards (`DeadlineStream` then bounds
/// each read and write with socket timeouts).
///
/// On Linux a nonblocking connect to a listener whose backlog is full fails
/// with `EAGAIN` without queueing anything (and the unconnected socket polls
/// as writable at once), so that case retries the connect until the
/// deadline; `EINPROGRESS` waits for writability and reads `SO_ERROR`.
fn connect_unix(path: &OsStr, deadline: Instant) -> Result<UnixStream, Failure> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt};

    let failed = |errno: Errno| io_failure(&io::Error::from(errno));
    let address = SocketAddrUnix::new(path).map_err(|_| Failure::Connection)?;
    let socket = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| Failure::Connection)?;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::Timeout);
        }
        match rustix::net::connect(&socket, &address) {
            Ok(()) => break,
            Err(Errno::INTR) => {}
            // The backlog is full: nothing was queued, so try again.
            Err(Errno::AGAIN) => std::thread::sleep(left.min(UNIX_RETRY)),
            Err(Errno::INPROGRESS | Errno::ALREADY) => {
                let mut fds = [PollFd::new(&socket, PollFlags::OUT)];
                let wait = Timespec::try_from(left).map_err(|_| Failure::Connection)?;
                match poll(&mut fds, Some(&wait)) {
                    Ok(0) => return Err(Failure::Timeout),
                    Ok(_) => match sockopt::socket_error(&socket) {
                        Ok(Ok(())) => break,
                        Ok(Err(errno)) | Err(errno) => return Err(failed(errno)),
                    },
                    Err(Errno::INTR) => {}
                    Err(errno) => return Err(failed(errno)),
                }
            }
            Err(Errno::ISCONN) => break,
            Err(errno) => return Err(failed(errno)),
        }
    }
    let stream = UnixStream::from(socket);
    stream
        .set_nonblocking(false)
        .map_err(|_| Failure::Connection)?;
    Ok(stream)
}

fn connect_tcp(addresses: &[SocketAddr], dial_deadline: Instant) -> Result<TcpStream, Failure> {
    let first_v6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let mut first = addresses.iter().filter(|ip| ip.is_ipv6() == first_v6);
    let mut other = addresses
        .iter()
        .filter(|ip| ip.is_ipv6() != first_v6)
        .peekable();
    let dual_stack = other.peek().is_some();
    let mut last = Failure::Connection;
    let mut count = addresses.len();
    while count > 0 {
        // Alternate families in DNS preference order; if one runs out, finish the other.
        for address in [first.next(), other.next()].into_iter().flatten() {
            let left = dial_deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Failure::Timeout);
            }
            // Give each family's first route time to connect on a slow link.
            // Then keep the original fair split among the remaining addresses.
            let shares = if dual_stack && addresses.len() - count < 2 {
                count.min(2)
            } else {
                count
            };
            let attempt = left / shares as u32;
            match TcpStream::connect_timeout(address, attempt) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = io_failure(&error),
            }
            count -= 1;
        }
    }
    if Instant::now() >= dial_deadline {
        return Err(Failure::Timeout);
    }
    Err(last)
}

impl Transport {
    pub(super) fn endpoint(
        address: Address,
        tls: Option<Arc<ClientConfig>>,
        paths: Option<EndpointPaths>,
    ) -> Transport {
        let plain = tls.is_none();
        let mut transport = Self::build(address, tls);
        if plain {
            transport.listeners = Some(Arc::new(listener::Check::system()));
            transport.local_endpoint = paths.map(|paths| LocalEndpoint {
                paths,
                last_default: Mutex::new(None),
            });
        }
        transport
    }

    #[cfg(test)]
    pub(super) fn new(address: Address, tls: Option<Arc<ClientConfig>>) -> Transport {
        Self::build(address, tls)
    }

    fn build(address: Address, tls: Option<Arc<ClientConfig>>) -> Transport {
        let (host_header, name_host) = match &address {
            Address::Tcp { host, port } if host.contains(':') => {
                (format!("[{host}]:{port}"), host.clone())
            }
            Address::Tcp { host, port } => (format!("{host}:{port}"), host.clone()),
            Address::Unix(_) => ("unix".to_string(), "unix".to_string()),
        };
        let tls = tls.map(|config| (config, crate::core::tls::server_name(&name_host)));
        Transport {
            address,
            host_header,
            tls_usable: tls.is_none() || foamy_helper::tls::cpu_supported(),
            tls,
            listeners: None,
            local_endpoint: None,
            generation: RwLock::new(0),
            idle: Mutex::new(Vec::new()),
            #[cfg(test)]
            before_write: Mutex::new(None),
        }
    }

    /// Proves each listener before a connection is used (plain HTTP; with
    /// TLS the pinned certificate is the proof).
    #[cfg(test)]
    pub fn with_listener_check(mut self, check: Arc<listener::Check>) -> Transport {
        self.listeners = Some(check);
        self
    }

    /// The Syncthing process the lifecycle code verified, for the strong
    /// form. Connections proven before it changed are not used again.
    pub fn verified_owner(&self, owner: listener::Owner) {
        if let Some(check) = &self.listeners {
            // Waits for a request being written under the old generation:
            // at most until that request's deadline, which can outlast
            // the waiting dial's budget.
            let mut generation = self.generation.write().unwrap_or_else(|e| e.into_inner());
            if check.set_owner(owner) {
                *generation += 1;
                self.idle.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
    }

    /// The listener check after a TCP connect (`Check::proven`).
    fn prove(
        &self,
        check: &listener::Check,
        stream: &TcpStream,
        before: &listener::Before,
        daemon: Option<&EndpointDaemon>,
        deadline: Instant,
    ) -> Result<Vec<(u32, u64)>, Failure> {
        let (Ok(local), Ok(peer)) = (stream.local_addr(), stream.peer_addr()) else {
            return Err(Failure::Connection);
        };
        let late = || Instant::now() >= deadline;
        // The GUI can queue connections before accept() installs their descriptors.
        // Back off between scans, using only the time left in this dial.
        let mut delay = Duration::from_millis(2);
        loop {
            match check.proven_inodes(local, peer, before, &late) {
                Ok(inodes) => {
                    let Some(daemon) = daemon else {
                        return Ok(Vec::new());
                    };
                    match listener::descriptors(&daemon.process, &inodes, &late) {
                        _ if late() => return Err(self.refused(listener::Refusal::RefusedLate)),
                        Ok(Some(slots)) => return Ok(slots),
                        Ok(None) => {}
                        Err(_) => return Err(Failure::Unverified),
                    }
                }
                Err(listener::Refusal::AcceptPending) => {}
                Err(reason) => return Err(self.refused(reason)),
            }
            std::thread::sleep(delay.min(deadline.saturating_duration_since(Instant::now())));
            if late() {
                return Err(Failure::Unverified);
            }
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }

    /// A listener check that passed its deadline is a timeout (one that had
    /// found a refusal first retires the kept connections), one whose proof
    /// changed form between its checks is stale; any other refusal leaves
    /// the listener unverified.
    fn refused(&self, refusal: listener::Refusal) -> Failure {
        match refusal {
            listener::Refusal::Late => Failure::Timeout,
            listener::Refusal::RefusedLate => {
                self.retire();
                Failure::Timeout
            }
            listener::Refusal::FormChanged => Failure::Stale,
            _ => Failure::Unverified,
        }
    }

    /// After a dial failed the listener check: the kept connections, idle
    /// or in use, reach a listener that no longer passes, so none of them
    /// is written to again.
    fn retire(&self) {
        // Waits for a write in progress, as `verified_owner` does.
        let mut generation = self.generation.write().unwrap_or_else(|e| e.into_inner());
        *generation += 1;
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn generation(&self) -> u64 {
        *self.generation.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The `Host` header value (Go's `URL.Host`), for same-origin checks.
    pub fn host(&self) -> &str {
        &self.host_header
    }

    fn dial(&self, deadline: Instant, require_daemon: bool) -> Result<Connection, Failure> {
        let remaining = |limit: Duration| -> Result<Duration, Failure> {
            let left = deadline
                .saturating_duration_since(Instant::now())
                .min(limit);
            if left.is_zero() {
                Err(Failure::Timeout)
            } else {
                Ok(left)
            }
        };
        let dial_deadline = Instant::now() + remaining(DIAL_TIMEOUT)?;
        let generation = self.generation();
        let daemon = if require_daemon {
            let owner = self
                .local_endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.daemon(dial_deadline));
            if Instant::now() >= dial_deadline {
                self.retire();
                return Err(Failure::Timeout);
            }
            owner
        } else {
            None
        };
        let strict = daemon
            .as_ref()
            .map(|daemon| listener::Check::for_daemon(daemon.owner));
        let check = if require_daemon {
            strict.as_ref()
        } else {
            self.listeners.as_deref()
        };
        let mut socket_fds = Vec::new();
        // The listener check's reads stop once the dial's deadline passed.
        let late = || Instant::now() >= dial_deadline;
        let socket = match &self.address {
            Address::Tcp { host, port } => {
                let addresses = resolve(host, *port, dial_deadline, system_lookup)?;
                // Before the connect; a failure counts only if the connect succeeds,
                // so a stopped Syncthing stays a refused connection.
                // A first check the deadline stopped leaves no time to connect
                // (`connect_tcp` returns `Timeout`).
                let before = check.map(|check| check.before(&addresses, &late));
                let stream = connect_tcp(&addresses, dial_deadline)?;
                if let (Some(check), Some(before)) = (check, &before) {
                    socket_fds =
                        self.prove(check, &stream, before, daemon.as_deref(), dial_deadline)?;
                }
                let _ = stream.set_nodelay(true);
                Socket::Tcp(stream)
            }
            Address::Unix(path) => {
                let stream = connect_unix(path, dial_deadline)?;
                if let Some(check) = check {
                    check
                        .unix(stream.as_fd(), &late)
                        .map_err(|refusal| self.refused(refusal))?;
                }
                Socket::Unix(stream)
            }
        };
        // A refused connect identifies an offline endpoint. A reachable listener
        // without a verified daemon must receive no request bytes.
        if require_daemon && daemon.is_none() {
            return Err(Failure::Unverified);
        }
        let stream = match &self.tls {
            None => Stream::Plain(DeadlineStream::new(socket, deadline)),
            Some((config, name)) => {
                if !self.tls_usable {
                    return Err(Failure::TlsUnsupported);
                }
                let handshake_deadline = Instant::now() + remaining(TLS_HANDSHAKE_TIMEOUT)?;
                // Go: "net/http: TLS handshake timeout" counts as a TLS
                // failure; the request's own deadline passing first is
                // Client.Timeout, a timeout.
                let expired = if handshake_deadline < deadline {
                    Failure::Tls
                } else {
                    Failure::Timeout
                };
                let connection = ClientConnection::new(Arc::clone(config), name.clone())
                    .map_err(|_| Failure::Tls)?;
                let mut tls =
                    StreamOwned::new(connection, DeadlineStream::new(socket, handshake_deadline));
                while tls.conn.is_handshaking() {
                    match tls.conn.complete_io(&mut tls.sock) {
                        Ok(_) => {}
                        Err(error) if is_deadline(&error) => return Err(expired),
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                            return Err(Failure::Tls);
                        }
                        Err(_) => return Err(Failure::Connection),
                    }
                }
                Stream::Tls(Box::new(tls))
            }
        };
        Ok(Connection {
            reader: BufReader::with_capacity(16 * 1024, stream),
            generation,
            daemon,
            socket_fds,
        })
    }

    /// The pool holds only connections of the current generation: `put_idle`
    /// checks it, and each new generation clears the pool, both under the
    /// generation's lock.
    fn take_idle(&self, method: &str, require_daemon: bool) -> Option<Connection> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        idle.retain(|(since, _)| now.saturating_duration_since(*since) < IDLE_TIMEOUT);
        while let Some(index) = idle
            .iter()
            .rposition(|(_, c)| c.daemon.is_some() == require_daemon)
        {
            let (since, connection) = idle.swap_remove(index);
            let age = now.saturating_duration_since(since);
            if connection.reader.get_ref().socket().stale() {
                continue;
            }
            if method != "GET" && age >= FRESH_FOR_MUTATIONS {
                continue;
            }
            return Some(connection);
        }
        None
    }

    fn put_idle(&self, connection: Connection) {
        let generation = self.generation.read().unwrap_or_else(|e| e.into_inner());
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < MAX_IDLE && connection.generation == *generation {
            idle.push((Instant::now(), connection));
        }
    }

    /// One request; `headers` are sent as given (the caller adds the API key).
    pub fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
        max_body: usize,
    ) -> Result<Response, Failure> {
        let deadline = Instant::now() + timeout;
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nUser-Agent: foamy-syncthing-helper\r\n",
            self.host_header
        );
        for (name, value) in headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        if method != "GET" || body.is_some() {
            head.push_str(&format!(
                "Content-Length: {}\r\n",
                body.map_or(0, <[u8]>::len)
            ));
        }
        head.push_str("\r\n");
        let mut message = head.into_bytes();
        if let Some(body) = body {
            message.extend_from_slice(body);
        }
        // A reused connection the server already closed fails before any
        // response byte: a GET then retries once on a new connection.
        let require_daemon = self.local_endpoint.is_some()
            && headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("X-API-Key"));
        if let Some(connection) = self.take_idle(method, require_daemon) {
            match self.exchange(connection, &message, require_daemon, deadline, max_body) {
                Ok(response) => return Ok(response),
                // Retired before the write: nothing was sent, so any method
                // dials again.
                Err((Failure::Stale, _)) => {}
                Err((failure, answered)) => {
                    if answered || method != "GET" || matches!(failure, Failure::Timeout) {
                        return Err(failure);
                    }
                }
            }
        }
        // A new connection whose proof went stale (an owner change during
        // the dial, or a change of form between its checks) carried nothing:
        // it is dialed once more.
        let mut redials = 1;
        loop {
            let attempt = self.dial(deadline, require_daemon).and_then(|connection| {
                self.exchange(connection, &message, require_daemon, deadline, max_body)
                    .map_err(|(failure, _)| failure)
            });
            match attempt {
                Err(Failure::Stale) if redials > 0 => redials -= 1,
                // A proof that went stale twice ends unverified, as one that
                // failed: no kept connection is written to again.
                Err(Failure::Stale | Failure::Unverified) => {
                    self.retire();
                    return Err(Failure::Unverified);
                }
                result => return result,
            }
        }
    }

    /// Runs `step` once, just before the next request is written.
    #[cfg(test)]
    pub(crate) fn before_next_write(&self, step: impl FnOnce() + Send + 'static) {
        *self.before_write.lock().unwrap() = Some(Box::new(step));
    }

    /// Writes the request and reads the response; the bool is "the server
    /// started answering".
    fn exchange(
        &self,
        mut connection: Connection,
        message: &[u8],
        require_daemon: bool,
        deadline: Instant,
        max_body: usize,
    ) -> Result<Response, (Failure, bool)> {
        if Instant::now() >= deadline {
            return Err((Failure::Timeout, false));
        }
        // Writing the request: the request's deadline (Go: Client.Timeout).
        connection.reader.get_mut().set_deadline(deadline);
        #[cfg(test)]
        if let Some(step) = self.before_write.lock().unwrap().take() {
            step();
        }
        {
            // A connection of an earlier generation carries nothing; the
            // read lock keeps a new generation from starting mid-write.
            let generation = self.generation.read().unwrap_or_else(|e| e.into_inner());
            if connection.generation != *generation {
                return Err((Failure::Stale, false));
            }
            if require_daemon && connection.daemon.is_none() {
                return Err((Failure::Unverified, false));
            }
            if let Some(daemon) = &connection.daemon {
                let end = deadline.min(Instant::now() + DIAL_TIMEOUT);
                if !daemon.current(end)
                    || !listener::still_holds(&daemon.process, &connection.socket_fds, &|| {
                        Instant::now() >= end
                    })
                {
                    if Instant::now() >= end {
                        drop(generation);
                        self.retire();
                        return Err((Failure::Timeout, false));
                    }
                    return Err((Failure::Stale, false));
                }
            }
            let stream = connection.reader.get_mut();
            stream
                .write_all(message)
                .and_then(|()| stream.flush())
                .map_err(|e| (io_failure(&e), false))?;
        }
        // The headers, interim 1xx ones included: 8 s from the written
        // request (Go: ResponseHeaderTimeout), within the request's deadline.
        let header_deadline = (Instant::now() + RESPONSE_HEADER_TIMEOUT).min(deadline);
        connection.reader.get_mut().set_deadline(header_deadline);
        let (status, headers) = loop {
            let (status, headers) = read_head(&mut connection.reader)?;
            // Interim 1xx responses precede the real one.
            if (100..200).contains(&status) && status != 101 {
                continue;
            }
            break (status, headers);
        };
        // The body: what is left of the request's deadline.
        connection.reader.get_mut().set_deadline(deadline);
        let header = |name: &str| {
            headers
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let location = header("Location").map(str::to_string);
        let mut reusable =
            !header("Connection").is_some_and(|v| v.to_ascii_lowercase().contains("close"));
        let chunked =
            header("Transfer-Encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let length = header("Content-Length").map(|v| v.trim().parse::<u64>());
        if !(200..300).contains(&status) {
            // Like Go, an error reply's body is not read; the connection goes.
            return Ok(Response {
                status,
                location,
                body: Some(Vec::new()),
            });
        }
        let mut body = Vec::new();
        let complete = if status == 204 || status == 304 {
            true
        } else if chunked {
            read_chunked(&mut connection.reader, &mut body, max_body).map_err(|error| {
                // Once chunk framing has started, premature EOF is a malformed response.
                let failure = if error.kind() == io::ErrorKind::UnexpectedEof {
                    Failure::Malformed
                } else {
                    io_failure(&error)
                };
                (failure, true)
            })?
        } else if let Some(length) = length {
            let length = length.map_err(|_| (Failure::Malformed, true))?;
            let wanted = length.min(max_body as u64 + 1);
            (&mut connection.reader)
                .take(wanted)
                .read_to_end(&mut body)
                .map_err(|e| (io_failure(&e), true))?;
            if (body.len() as u64) < wanted {
                return Err((Failure::Malformed, true));
            }
            body.len() as u64 == length
        } else {
            reusable = false;
            (&mut connection.reader)
                .take(max_body as u64 + 1)
                .read_to_end(&mut body)
                .map_err(|e| (io_failure(&e), true))?;
            true
        };
        if body.len() > max_body {
            return Ok(Response {
                status,
                location,
                body: None,
            });
        }
        if complete && reusable && connection.reader.buffer().is_empty() {
            self.put_idle(connection);
        }
        Ok(Response {
            status,
            location,
            body: Some(body),
        })
    }
}

/// The status line and headers.
type Head = (u16, Vec<(String, String)>);

fn read_head(reader: &mut BufReader<Stream>) -> Result<Head, (Failure, bool)> {
    let mut total = 0usize;
    let mut answered = false;
    let mut next_line = |reader: &mut BufReader<Stream>| -> Result<String, (Failure, bool)> {
        let mut line = Vec::new();
        let read = (&mut *reader)
            .take((MAX_HEADER_BYTES - total.min(MAX_HEADER_BYTES)) as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| (io_failure(&e), answered))?;
        if read == 0 {
            return Err((
                if answered {
                    Failure::Malformed
                } else {
                    Failure::Connection
                },
                answered,
            ));
        }
        answered = true;
        total += read;
        if total > MAX_HEADER_BYTES || !line.ends_with(b"\n") {
            return Err((Failure::Malformed, true));
        }
        while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            line.pop();
        }
        String::from_utf8(line).map_err(|_| (Failure::Malformed, true))
    };
    let status_line = next_line(reader)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let status = parts.next().and_then(|code| code.parse::<u16>().ok());
    let (true, Some(status)) = (version.starts_with("HTTP/1."), status) else {
        return Err((Failure::Malformed, true));
    };
    let mut headers = Vec::new();
    loop {
        let line = next_line(reader)?;
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((Failure::Malformed, true));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    if version == "HTTP/1.0"
        && !headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("Connection") && v.eq_ignore_ascii_case("keep-alive")
        })
    {
        headers.push(("Connection".into(), "close".into()));
    }
    Ok((status, headers))
}

/// Decodes a chunked body into `body` (at most `max + 1` bytes kept);
/// true when the terminating chunk and trailers were read.
fn read_chunked<R: BufRead>(reader: &mut R, body: &mut Vec<u8>, max: usize) -> io::Result<bool> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "bad chunk");
    let mut overhead = 0usize;
    loop {
        let mut line = Vec::new();
        (&mut *reader).take(1024).read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Err(invalid());
        }
        // As Go's net/http reads it: the line ends in CRLF and holds no other
        // CR; blanks at its end and an extension after `;` go; the rest is 1
        // to 16 hex digits.
        let Some(mut text) = line
            .strip_suffix(b"\r\n")
            .filter(|text| !text.contains(&b'\r'))
        else {
            return Err(invalid());
        };
        while let [rest @ .., b' ' | b'\t'] = text {
            text = rest;
        }
        let digits = text.split(|b| *b == b';').next().unwrap_or_default();
        if digits.is_empty() || digits.len() > 16 || !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid());
        }
        let digits = std::str::from_utf8(digits).map_err(|_| invalid())?;
        let size = usize::from_str_radix(digits, 16).map_err(|_| invalid())?;
        // Only data counts against the body cap, so long extensions on tiny
        // chunks would let a peer stream until the request deadline. Each
        // chunk pays for 16 bytes of framing plus twice its size.
        overhead =
            (overhead + line.len()).saturating_sub(size.saturating_mul(2).saturating_add(16));
        if overhead > MAX_CHUNK_OVERHEAD {
            return Err(invalid());
        }
        if size == 0 {
            // Trailers until an empty line, all of them within one bound (Go
            // refuses a trailer longer than its 4 KiB read buffer).
            let mut left = MAX_TRAILER_BYTES;
            loop {
                let mut trailer = Vec::new();
                let read = (&mut *reader)
                    .take(left as u64)
                    .read_until(b'\n', &mut trailer)?;
                if !trailer.ends_with(b"\n") {
                    return Err(invalid());
                }
                if trailer == b"\r\n" || trailer == b"\n" {
                    return Ok(true);
                }
                left -= read;
            }
        }
        // Over the cap: keep one byte more than allowed and stop (no
        // arithmetic on the peer's size can wrap).
        let room = (max + 1).saturating_sub(body.len());
        let wanted = size.min(room);
        let before = body.len();
        (&mut *reader).take(wanted as u64).read_to_end(body)?;
        if body.len() - before != wanted {
            return Err(invalid());
        }
        if body.len() > max {
            return Ok(false);
        }
        let mut end = [0u8; 2];
        reader.read_exact(&mut end)?;
        if &end != b"\r\n" {
            return Err(invalid());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // All identity evidence is synthetic. A socket pair carries a neutral
    // marker through the ordinary write path without starting any service.
    #[test]
    fn credential_writes_require_current_proof_and_recover_after_restart() {
        use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
        use std::fs;
        use std::os::unix::fs::{MetadataExt, symlink};

        let root = std::env::temp_dir().join(format!("foamy-write-proof-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let proc = root.join("proc");
        let task = proc.join("71");
        fs::create_dir_all(task.join("fd")).unwrap();
        fs::create_dir(task.join("fdinfo")).unwrap();
        let installed = root.join("syncthing");
        fs::write(&installed, b"fixture executable").unwrap();
        symlink(&installed, task.join("exe")).unwrap();
        let lock = root.join("syncthing.lock");
        fs::write(&lock, b"").unwrap();
        symlink(&lock, task.join("fd/4")).unwrap();
        let ino = fs::metadata(&lock).unwrap().ino();
        let mnt = statx(CWD, &lock, AtFlags::empty(), StatxFlags::MNT_ID)
            .unwrap()
            .stx_mnt_id;
        let record = format!("1: FLOCK ADVISORY WRITE 71 00:00:{ino} 0 EOF");
        let info = format!("mnt_id: {mnt}\nino: {ino}\nlock: {record}\n");
        let slot = task.join("fdinfo/4");
        let start = |tick| {
            fs::write(
                task.join("stat"),
                format!("71 (fixture) S 1 {}{tick}", "0 ".repeat(17)),
            )
            .unwrap()
        };
        start(7);
        fs::write(proc.join("locks"), &record).unwrap();
        fs::write(&slot, "").unwrap();
        let deadline = || Instant::now() + Duration::from_secs(3);
        let selection = || EndpointPaths {
            config: root.join("config.xml").to_str().unwrap().to_owned(),
            lock: Some(lock.clone()),
            default_only: true,
        };
        let launch = format!("syncthing\0serve\0--home\0{}\0", root.display());
        fs::write(task.join("cmdline"), &launch).unwrap();
        let proof = || {
            EndpointDaemon::find_in(&proc, &installed, &selection(), None, deadline()).map(Arc::new)
        };
        let transport = Transport::endpoint(
            Address::Unix(root.join("unused").into()),
            None,
            Some(selection()),
        );
        let send = |daemon, required, expected: bool| {
            let (client, mut witness) = UnixStream::pair().unwrap();
            witness
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap();
            let stream = Stream::Plain(DeadlineStream::new(Socket::Unix(client), deadline()));
            let connection = Connection {
                reader: BufReader::new(stream),
                generation: 0,
                daemon,
                socket_fds: Vec::new(),
            };
            let result = transport.exchange(connection, b"marker", required, deadline(), 16);
            let mut bytes = [0; 6];
            match witness.read(&mut bytes) {
                Ok(6) => {
                    assert!(expected, "a refused write reached the socket");
                    assert_eq!(&bytes, b"marker");
                }
                Ok(0) => assert!(!expected, "the verified write was missing"),
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => assert!(!expected),
                other => panic!("unexpected write result {other:?}"),
            }
            result.map(|r| r.status).map_err(|(why, _)| why)
        };
        assert!(proof().is_none());
        assert!(matches!(send(None, true, false), Err(Failure::Unverified)));
        assert!(matches!(send(None, false, true), Ok(204)));

        fs::write(&slot, &info).unwrap();
        assert!(matches!(send(proof(), true, true), Ok(204)));

        // Queue the health connection last. Ordinary HTTP dispatch must still
        // select the authenticated pool for an API request and preserve health.
        let queue = |daemon| {
            let (client, peer) = UnixStream::pair().unwrap();
            let stream = Stream::Plain(DeadlineStream::new(Socket::Unix(client), deadline()));
            transport.put_idle(Connection {
                reader: BufReader::new(stream),
                generation: 0,
                daemon,
                socket_fds: Vec::new(),
            });
            peer
        };
        let api = queue(Some(proof().unwrap()));
        let health = queue(None);
        for (mut peer, path, headers) in [
            (
                api,
                "/rest/system/status",
                vec![("X-API-Key", "fixture-only")],
            ),
            (health, "/rest/noauth/health", Vec::new()),
        ] {
            let mut reply = peer.try_clone().unwrap();
            transport.before_next_write(move || {
                reply
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .unwrap()
            });
            let response = transport
                .request("GET", path, &headers, None, Duration::from_secs(2), 128)
                .unwrap();
            assert_eq!(response.status, 204);
            let mut bytes = String::new();
            peer.read_to_string(&mut bytes).unwrap();
            assert!(bytes.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
            assert_eq!(bytes.contains("\r\nX-API-Key: "), !headers.is_empty());
        }

        // A separate config/data launch also identifies its lock without any
        // manager or endpoint reply, including when the launcher set the paths.
        let config = root.join("settings/config.xml");
        let custom = |hint| {
            EndpointDaemon::find_in(
                &proc,
                &installed,
                &EndpointPaths {
                    config: config.to_str().unwrap().to_owned(),
                    lock: hint,
                    default_only: false,
                },
                None,
                deadline(),
            )
            .map(Arc::new)
        };
        fs::write(task.join("cmdline"), b"syncthing\0serve\0").unwrap();
        fs::write(
            task.join("environ"),
            format!(
                "STCONFDIR={}\0STDATADIR={}\0",
                root.join("settings").display(),
                root.display()
            ),
        )
        .unwrap();
        let unrelated = (100..124)
            .map(|pid| format!("1: FLOCK ADVISORY WRITE {pid} 00:00:{pid} 0 EOF\n"))
            .collect::<String>();
        fs::write(proc.join("locks"), format!("{unrelated}{record}")).unwrap();
        let external = custom(None)
            .expect("the external daemon holds the lock for its split config and data paths");
        assert!(matches!(send(Some(external), true, true), Ok(204)));
        fs::write(
            task.join("environ"),
            b"STCONFDIR=/other\0STDATADIR=/elsewhere\0",
        )
        .unwrap();
        assert!(custom(None).is_none());
        assert!(
            custom(Some(lock.clone())).is_none(),
            "a matching lock cannot override a different configured daemon"
        );

        fs::write(task.join("cmdline"), &launch).unwrap();
        let kept = proof().unwrap();
        start(8);
        assert!(matches!(send(Some(kept), true, false), Err(Failure::Stale)));
        assert!(matches!(send(proof(), true, true), Ok(204)));
        let kept = proof().unwrap();
        fs::write(&slot, "").unwrap();
        assert!(matches!(send(Some(kept), true, false), Err(Failure::Stale)));
        assert!(proof().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    fn chunked(input: &[u8], max: usize) -> (io::Result<bool>, Vec<u8>) {
        let mut body = Vec::new();
        let result = read_chunked(&mut Cursor::new(input.to_vec()), &mut body, max);
        (result, body)
    }

    /// A loopback peer that reads one request, sends `first`, then `piece`
    /// every 50 ms for as long as the client listens.
    fn trickler(first: &'static [u8], piece: &'static [u8]) -> Transport {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && peer.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = peer.write_all(first);
            while peer.write_all(piece).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let address = Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        Transport::new(address, None)
    }

    #[test]
    fn a_trickling_peer_cannot_outlast_the_request_deadline() {
        for (first, piece) in [
            // Headers that never end.
            (&b"HTTP/1.1 200 OK\r\n"[..], &b"X-Trickle: 1\r\n"[..]),
            // A body that never completes.
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n"[..],
                &b" "[..],
            ),
            // The oversized chunk has yet to deliver even the bounded prefix.
            (
                &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n"[..],
                &b"x"[..],
            ),
        ] {
            let transport = trickler(first, piece);
            let started = Instant::now();
            let result = transport.request(
                "GET",
                "/rest/noauth/health",
                &[],
                None,
                Duration::from_millis(700),
                1 << 20,
            );
            let took = started.elapsed();
            assert!(matches!(result, Err(Failure::Timeout)), "{first:?}");
            assert!(
                took >= Duration::from_millis(650) && took < Duration::from_millis(1500),
                "{took:?}"
            );
        }
    }

    #[test]
    fn a_silent_address_family_leaves_time_for_a_working_route() {
        use std::net::TcpListener;

        let silent = TcpListener::bind("[::1]:0").unwrap();
        // One queued connection fills a zero backlog on Linux. Further connects time out.
        rustix::net::listen(&silent, 0).unwrap();
        let v6 = silent.local_addr().unwrap();
        let _queued = TcpStream::connect_timeout(&v6, Duration::from_secs(1)).unwrap();
        let serving = TcpListener::bind("127.0.0.1:0").unwrap();
        let v4 = serving.local_addr().unwrap();
        let mut addresses = vec![v6; 12];
        addresses.push(v4);

        let start = Instant::now();
        let stream = connect_tcp(&addresses, start + DIAL_TIMEOUT).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), v4);
        assert!(
            start.elapsed() < Duration::from_millis(2400),
            "the dead IPv6 routes used almost the whole dial budget: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_full_unix_backlog_ends_at_the_dial_deadline() {
        let directory =
            std::env::temp_dir().join(format!("foamy-syncthing-backlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("gui.sock");
        // A listener that never accepts, its backlog filled by nonblocking
        // connects until one fails. A backlog of one keeps that to a few
        // descriptors: thousands (the default backlog) would cross the
        // descriptor bounds of tests that run beside this one.
        let address = rustix::net::SocketAddrUnix::new(&path).unwrap();
        let listener = rustix::net::socket_with(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            rustix::net::SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::bind(&listener, &address).unwrap();
        rustix::net::listen(&listener, 1).unwrap();
        let mut queued = Vec::new();
        loop {
            let socket = rustix::net::socket_with(
                rustix::net::AddressFamily::UNIX,
                rustix::net::SocketType::STREAM,
                rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
                None,
            )
            .unwrap();
            if rustix::net::connect(&socket, &address).is_err() {
                break;
            }
            queued.push(socket);
            assert!(queued.len() < 16, "the backlog never filled");
        }
        let transport = Transport::new(Address::Unix(path.clone().into_os_string()), None);
        let started = Instant::now();
        let result = transport.request(
            "GET",
            "/rest/noauth/health",
            &[],
            None,
            Duration::from_secs(10),
            1 << 20,
        );
        let took = started.elapsed();
        assert!(
            matches!(result, Err(Failure::Timeout)),
            "{:?}",
            result.err()
        );
        assert!(
            took >= DIAL_TIMEOUT - Duration::from_millis(50)
                && took < DIAL_TIMEOUT + Duration::from_millis(1500),
            "{took:?}"
        );
        // A listener that accepts connects at once; one that is gone is refused.
        drop((listener, queued));
        std::fs::remove_file(&path).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let stream = connect_unix(path.as_os_str(), deadline).unwrap();
        let mut flags = rustix::fs::fcntl_getfl(&stream).unwrap();
        flags &= rustix::fs::OFlags::NONBLOCK;
        assert!(flags.is_empty(), "the connected socket is blocking");
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            connect_unix(path.as_os_str(), deadline),
            Err(Failure::Connection)
        ));
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn stalled(_: &str, _: u16) -> io::Result<Vec<SocketAddr>> {
        std::thread::sleep(Duration::from_secs(6));
        Err(io::ErrorKind::TimedOut.into())
    }

    fn answered(_: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from(([127, 0, 0, 9], port))])
    }

    fn many(_: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok((1..=200)
            .map(|n| SocketAddr::from(([127, 0, 0, n], port)))
            .collect())
    }

    fn unanswered(_: &str, _: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::ErrorKind::NotFound.into())
    }

    #[test]
    fn a_name_lookup_ends_at_the_dial_deadline() {
        // A resolver that doesn't answer (a DNS server that drops queries):
        // the lookup gives up at the dial bound, as a timeout, like Go's.
        let started = Instant::now();
        let result = resolve("gui.test", 8384, started + DIAL_TIMEOUT, stalled);
        let took = started.elapsed();
        assert!(matches!(result, Err(Failure::Timeout)), "{result:?}");
        assert!(
            took >= DIAL_TIMEOUT - Duration::from_millis(50)
                && took < DIAL_TIMEOUT + Duration::from_millis(500),
            "{took:?}"
        );
        // An answer or a refusal comes back as it is.
        let soon = || Instant::now() + Duration::from_secs(1);
        let addresses = resolve("gui.test", 8384, soon(), answered).unwrap();
        assert_eq!(addresses, [SocketAddr::from(([127, 0, 0, 9], 8384))]);
        // A name with many addresses: the first MAX_ADDRESSES, in order.
        let addresses = resolve("gui.test", 8384, soon(), many).unwrap();
        assert_eq!(addresses, many("", 8384).unwrap()[..MAX_ADDRESSES]);
        assert!(matches!(
            resolve("gui.test", 1, soon(), unanswered),
            Err(Failure::Dns)
        ));
        // IP literals need no lookup (the lookup here would refuse them).
        for (host, ip) in [("127.0.0.1", "127.0.0.1"), ("::1", "::1")] {
            let addresses = resolve(host, 8384, soon(), unanswered).unwrap();
            assert_eq!(addresses, [SocketAddr::new(ip.parse().unwrap(), 8384)]);
        }
        // A deadline already gone never starts a lookup.
        assert!(matches!(
            resolve("gui.test", 1, Instant::now(), answered),
            Err(Failure::Timeout)
        ));
        // Stalled lookups hold their slot until the resolver returns; once
        // all of them are taken, a dial times out without starting one.
        while LOOKUPS.load(Ordering::Acquire) < MAX_LOOKUPS {
            let left = Instant::now() + Duration::from_millis(5);
            assert!(matches!(
                resolve("gui.test", 1, left, stalled),
                Err(Failure::Timeout)
            ));
        }
        let started = Instant::now();
        assert!(matches!(
            resolve("gui.test", 1, soon(), answered),
            Err(Failure::Timeout)
        ));
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(resolve("127.0.0.1", 1, soon(), answered).is_ok());
    }

    #[test]
    fn chunked_bodies_decode_within_the_cap() {
        let (result, body) = chunked(b"3\r\nabc\r\n2;ext=1\r\nde\r\n0\r\nTrailer: x\r\n\r\n", 100);
        assert!(result.unwrap());
        assert_eq!(body, b"abcde");
        // Blanks at the end of a size line go, as in Go.
        let (result, body) = chunked(b"3 \t\r\nabc\r\n2;x \r\nde\r\n0\r\n\r\n", 100);
        assert!(result.unwrap());
        assert_eq!(body, b"abcde");
        // Too much: one byte over the cap is kept, then it stops.
        let (result, body) = chunked(b"5\r\nabcde\r\n0\r\n\r\n", 3);
        assert!(!result.unwrap());
        assert_eq!(body, b"abcd");
        // A size near usize::MAX can't wrap the check or allocate.
        let (result, body) = chunked(b"ffffffffffffffff\r\nabcd", 3);
        assert!(!result.unwrap());
        assert_eq!(body, b"abcd");
        // Trailers up to 8 KiB in all are read and dropped.
        let mut trailers = b"1\r\na\r\n0\r\n".to_vec();
        trailers.extend_from_slice(format!("X: {}\r\n\r\n", "y".repeat(8180)).as_bytes());
        let (result, body) = chunked(&trailers, 100);
        assert!(result.unwrap());
        assert_eq!(body, b"a");
        // Many small chunks decode; each size line may carry an extension.
        let mut small = format!("1;{}\r\na\r\n", "x".repeat(1000)).into_bytes();
        small.extend(b"1\r\na\r\n".repeat(20000));
        small.extend_from_slice(b"0\r\n\r\n");
        let (result, body) = chunked(&small, 1 << 20);
        assert!(result.unwrap());
        assert_eq!(body.len(), 20001);
        // Long extensions on small chunks count together: a peer can't send
        // about 1000 bytes of framing per data byte until the request deadline.
        let mut extended = format!("1;{}\r\na\r\n", "x".repeat(1000))
            .repeat(20)
            .into_bytes();
        extended.extend_from_slice(b"0\r\n\r\n");
        // Many short trailer lines count together: a peer can't stream them
        // until the request deadline.
        let mut endless = b"0\r\n".to_vec();
        endless.extend(b"X: y\r\n".repeat(2000));
        endless.extend_from_slice(b"\r\n");
        let mut long = b"0\r\n".to_vec();
        long.extend_from_slice(format!("X: {}\r\n\r\n", "y".repeat(8200)).as_bytes());
        for bad in [
            &b"zz\r\n"[..],
            b"3\r\nab",
            b"10000000000000000\r\n",
            // A size line is hex digits and ends in exactly CRLF, as Go's
            // net/http reads it: no blank or sign before the digits, no blank
            // between them and an extension, no bare LF, no other CR.
            b" 3\r\nabc\r\n0\r\n\r\n",
            b"3 ;x\r\nabc\r\n0\r\n\r\n",
            b"+3\r\nabc\r\n0\r\n\r\n",
            b"3\nabc\r\n0\r\n\r\n",
            b"3\r\r\nabc\r\n0\r\n\r\n",
            b"3\r\nabc\r\n0\r\nno end",
            // Each chunk's data ends in exactly CRLF.
            b"3\r\nabcX0\r\n\r\n",
            b"3\r\nabc\rX0\r\n\r\n",
            b"3\r\nabc\n0\r\n\r\n",
            b"3\r\nabc",
            &endless,
            &long,
            &extended,
        ] {
            assert!(
                chunked(bad, 100).0.is_err(),
                "{}",
                String::from_utf8_lossy(&bad[..bad.len().min(64)])
            );
        }
    }

    /// One request head from `peer`; its request line ("" at end of input).
    fn read_request(peer: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && peer.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head);
        head.lines().next().unwrap_or("").to_string()
    }

    const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";

    /// A loopback peer whose keep-alive timer fires just as the client
    /// reuses the connection: it answers the first request, reads the
    /// second on the same connection and closes it unanswered. With
    /// `serve_retry` it answers one more connection. Every request line it
    /// reads comes over the channel, before its reply is written. The
    /// listener comes back so that a test can see whether the client made
    /// another connection.
    fn drops_the_second_request(
        serve_retry: bool,
    ) -> (Transport, std::net::TcpListener, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepting = listener.try_clone().unwrap();
        let (lines, received) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut peer, _) = accepting.accept().unwrap();
            let _ = lines.send(read_request(&mut peer));
            peer.write_all(REPLY).unwrap();
            let _ = lines.send(read_request(&mut peer));
            drop(peer);
            if serve_retry {
                let (mut peer, _) = accepting.accept().unwrap();
                let _ = lines.send(read_request(&mut peer));
                peer.write_all(REPLY).unwrap();
            }
        });
        let address = Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        (Transport::new(address, None), listener, received)
    }

    #[test]
    fn a_dropped_keep_alive_connection_retries_a_get_but_never_a_mutation() {
        let timeout = Duration::from_secs(5);
        let status = "GET /rest/system/status HTTP/1.1";
        let get = |transport: &Transport| {
            transport.request("GET", "/rest/system/status", &[], None, timeout, 1024)
        };
        // The second GET reuses the idle connection, finds it closed before
        // any reply and is sent once more on a new connection.
        let (transport, _listener, lines) = drops_the_second_request(true);
        for _ in 0..2 {
            let response = get(&transport).expect("a GET on a closed keep-alive connection");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_deref(), Some(&b"{}"[..]));
        }
        assert_eq!(lines.try_iter().collect::<Vec<_>>(), [status; 3]);
        // A mutation in the same place fails and is never sent again: the
        // server may have carried it out before it closed the connection.
        let (transport, listener, lines) = drops_the_second_request(false);
        get(&transport).unwrap();
        let result = transport.request(
            "POST",
            "/rest/db/scan?folder=docs",
            &[],
            None,
            timeout,
            1024,
        );
        assert!(
            matches!(result, Err(Failure::Connection)),
            "a mutation on a closed keep-alive connection must fail at once, not be sent again: {:?}",
            result.err()
        );
        assert_eq!(
            lines.try_iter().collect::<Vec<_>>(),
            [status, "POST /rest/db/scan?folder=docs HTTP/1.1"]
        );
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
            "the mutation was sent again on a new connection"
        );
    }

    /// A loopback peer that reads one request, writes `reply` and closes.
    fn replies(reply: Vec<u8>) -> Transport {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            read_request(&mut peer);
            let _ = peer.write_all(&reply);
        });
        let address = Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        Transport::new(address, None)
    }

    #[test]
    fn truncated_chunks_are_malformed() {
        for chunk in [
            b"3\r\nabc".as_slice(),
            b"3\r\nabc\r",
            b"ffffffffffffffff\r\nab",
        ] {
            let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            reply.extend_from_slice(chunk);
            let result = replies(reply).request("GET", "/", &[], None, Duration::from_secs(5), 3);
            assert!(matches!(result, Err(Failure::Malformed)), "{chunk:?}");
        }
    }

    #[test]
    fn malformed_or_oversized_replies_are_distinct_from_disconnects() {
        let mut huge = b"HTTP/1.1 200 OK\r\nX-Padding: ".to_vec();
        huge.resize(huge.len() + MAX_HEADER_BYTES, b'a');
        huge.extend_from_slice(b"\r\n\r\n");
        // The cap is on all header lines together, not on each line.
        let mut many = b"HTTP/1.1 200 OK\r\n".to_vec();
        while many.len() <= MAX_HEADER_BYTES {
            many.extend_from_slice(b"X-Padding: aaaaaaaaaaaaaaaa\r\n");
        }
        many.extend_from_slice(b"\r\n");
        for (name, reply) in [
            ("headers over the cap", huge),
            ("many header lines over the cap", many),
            (
                "a short body",
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc".to_vec(),
            ),
            (
                "a length that is not a number",
                b"HTTP/1.1 200 OK\r\nContent-Length: ten\r\n\r\n".to_vec(),
            ),
            ("not HTTP", b"SSH-2.0-OpenSSH_9.9\r\n\r\n".to_vec()),
            (
                "a status that is not a number",
                b"HTTP/1.1 OK\r\n\r\n".to_vec(),
            ),
            (
                "another protocol",
                b"RTSP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
            ),
        ] {
            let result = replies(reply).request(
                "GET",
                "/rest/system/status",
                &[],
                None,
                Duration::from_secs(5),
                1024,
            );
            assert!(
                matches!(result, Err(Failure::Malformed)),
                "{name} must be a malformed response, got {:?}",
                result.err()
            );
        }
    }
}
