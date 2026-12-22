//! Transport: TCP + rustls (implicit TLS, or a plain greeting followed by a
//! mandatory STARTTLS upgrade), buffered line I/O with an inactivity
//! timeout and cancellation, and the failure type that carries the
//! connection-error taxonomy.
//!
//! Waiting for the server uses `poll` on Unix and `WSAPoll` on Windows. Both
//! wait for the server socket and a local wake-up socket, so cancellation
//! through [`CancelToken::on_cancel`] can interrupt an IMAP IDLE wait.
//!
//! There is no code path that authenticates over a plain stream and none
//! that disables certificate verification: [`tls_config`] always builds a
//! verifying configuration; [`TrustRoots`] only adds roots.

use crate::provider::TrustRoots;
use rumomail_core::account::{
    ConnectionErrorKind, ConnectionFailure, ConnectionStage, MailProvider,
};
use rumomail_core::cancel::CancelHook;
use rumomail_core::{AccountId, CancelToken, Error};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::net::UdpSocket as WakeSocket;
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream as WakeSocket;
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, RawSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A failed transport or sign-in step, by what the user can do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fail {
    pub kind: ConnectionErrorKind,
    /// The server's words or the I/O error. Never a credential.
    pub detail: String,
}

impl Fail {
    pub fn new(kind: ConnectionErrorKind, detail: impl Into<String>) -> Self {
        Fail {
            kind,
            detail: detail.into(),
        }
    }

    pub fn protocol(detail: impl Into<String>) -> Self {
        Fail::new(ConnectionErrorKind::Protocol, detail)
    }

    /// The crate-level error for a backend call that hit this failure.
    pub fn into_error(self, provider: MailProvider, account_id: AccountId) -> Error {
        use ConnectionErrorKind as K;
        match self.kind {
            K::ServerBusy => Error::RateLimited { retry_after: None },
            K::Cancelled => Error::Cancelled,
            // The transport broke in the middle of a session.
            K::Protocol | K::Other
                if self.detail.starts_with("connection closed")
                    || self.detail.starts_with("i/o:") =>
            {
                Error::Network(self.detail)
            }
            kind => {
                let detail = self.detail.clone();
                match ConnectionFailure::new(ConnectionStage::ImapConnect, kind, &self.detail)
                    .into_error(provider)
                {
                    Error::AuthRequired { message, .. } => Error::AuthRequired {
                        account_id: Some(account_id),
                        message,
                    },
                    Error::Network(message) if !detail.is_empty() => {
                        Error::Network(format!("{message} ({detail})"))
                    }
                    other => other,
                }
            }
        }
    }
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        classify_io(&e)
    }
}

/// Map an I/O error (including rustls errors wrapped in one) to the
/// taxonomy.
pub fn classify_io(e: &io::Error) -> Fail {
    use ConnectionErrorKind as K;
    if let Some(tls) = e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
        return classify_tls(tls);
    }
    let kind = match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => K::Timeout,
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::AddrNotAvailable => K::Unreachable,
        io::ErrorKind::UnexpectedEof => {
            return Fail::new(K::Unreachable, "connection closed by the server");
        }
        _ => K::Other,
    };
    Fail::new(kind, format!("i/o: {e}"))
}

fn classify_tls(e: &rustls::Error) -> Fail {
    use ConnectionErrorKind as K;
    match e {
        rustls::Error::InvalidCertificate(reason) => {
            Fail::new(K::CertificateInvalid, format!("{reason:?}"))
        }
        rustls::Error::NoCertificatesPresented => {
            Fail::new(K::CertificateInvalid, "no certificate presented")
        }
        // The peer answered with something that is not TLS.
        rustls::Error::InvalidMessage(_) => Fail::new(
            K::TlsUnavailable,
            "the server did not answer with TLS on this port",
        ),
        other => Fail::new(K::Protocol, format!("TLS: {other}")),
    }
}

/// A verifying TLS client configuration for `roots`.
pub fn tls_config(roots: &TrustRoots) -> Result<Arc<ClientConfig>, Fail> {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let TrustRoots::PublicAnd(extra) = roots {
        for der in extra {
            store
                .add(CertificateDer::from(der.clone()))
                .map_err(|e| Fail::new(ConnectionErrorKind::Other, format!("trust root: {e}")))?;
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Fail::new(ConnectionErrorKind::Other, format!("TLS setup: {e}")))?
        .with_root_certificates(store)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Timeouts and cancellation of one connection.
#[derive(Clone, Debug)]
pub struct IoOptions {
    pub connect_timeout: Duration,
    /// Longest silence tolerated while waiting for the server.
    pub io_timeout: Duration,
    pub cancel: Option<CancelToken>,
}

impl Default for IoOptions {
    fn default() -> Self {
        IoOptions {
            connect_timeout: Duration::from_secs(15),
            io_timeout: Duration::from_secs(60),
            cancel: None,
        }
    }
}

/// A byte stream with a settable read timeout.
pub trait Wire: Read + Write + Send {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()>;
    fn shutdown(&mut self);
    /// The socket to sleep on in `poll(2)`; `None` falls back to short
    /// timed reads.
    #[cfg(unix)]
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
    /// The socket to sleep on in `WSAPoll` on Windows.
    #[cfg(windows)]
    fn raw_socket(&self) -> Option<RawSocket> {
        None
    }
    /// Whether a read can make progress without the socket becoming
    /// readable (TLS plaintext already decrypted, or TLS data to flush).
    fn buffered(&mut self) -> bool {
        false
    }
    /// The plain TCP stream, for a STARTTLS upgrade; `None` once encrypted.
    fn into_tcp(self: Box<Self>) -> Option<TcpStream> {
        None
    }
}

/// See [`Wire::into_tcp`].
pub fn wire_into_tcp(wire: Box<dyn Wire>) -> Option<TcpStream> {
    wire.into_tcp()
}

impl Wire for TcpStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
    fn shutdown(&mut self) {
        let _ = TcpStream::shutdown(self, std::net::Shutdown::Both);
    }
    #[cfg(unix)]
    fn raw_fd(&self) -> Option<RawFd> {
        Some(self.as_raw_fd())
    }
    #[cfg(windows)]
    fn raw_socket(&self) -> Option<RawSocket> {
        Some(self.as_raw_socket())
    }
    fn into_tcp(self: Box<Self>) -> Option<TcpStream> {
        Some(*self)
    }
}

macro_rules! tls_wire {
    ($conn:ty) => {
        impl Wire for StreamOwned<$conn, TcpStream> {
            fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
                self.sock.set_read_timeout(timeout)
            }
            fn shutdown(&mut self) {
                self.conn.send_close_notify();
                let _ = self.conn.complete_io(&mut self.sock);
                let _ = self.sock.shutdown(std::net::Shutdown::Both);
            }
            #[cfg(unix)]
            fn raw_fd(&self) -> Option<RawFd> {
                Some(self.sock.as_raw_fd())
            }
            #[cfg(windows)]
            fn raw_socket(&self) -> Option<RawSocket> {
                Some(self.sock.as_raw_socket())
            }
            fn buffered(&mut self) -> bool {
                if self.conn.wants_write() {
                    return true;
                }
                match self.conn.process_new_packets() {
                    Ok(state) => state.plaintext_bytes_to_read() > 0,
                    // Let the read report it.
                    Err(_) => true,
                }
            }
        }
    };
}
tls_wire!(ClientConnection);
tls_wire!(rustls::ServerConnection);

/// Resolve and connect, trying each address.
pub fn connect_tcp(host: &str, port: u16, options: &IoOptions) -> Result<TcpStream, Fail> {
    use ConnectionErrorKind as K;
    if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(Fail::new(K::Cancelled, ""));
    }
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| Fail::new(K::HostNotFound, format!("{host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(Fail::new(K::HostNotFound, host.to_owned()));
    }
    let mut last = Fail::new(K::Unreachable, host.to_owned());
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, options.connect_timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(options.io_timeout));
                return Ok(stream);
            }
            Err(e) => {
                last = classify_io(&e);
                if last.kind == K::Other {
                    last.kind = K::Unreachable;
                }
            }
        }
        if options.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(Fail::new(K::Cancelled, ""));
        }
    }
    Err(last)
}

/// Run the TLS handshake on `tcp`, verifying the certificate for `host`.
pub fn tls_handshake(
    mut tcp: TcpStream,
    host: &str,
    config: &Arc<ClientConfig>,
    options: &IoOptions,
) -> Result<Box<dyn Wire>, Fail> {
    use ConnectionErrorKind as K;
    let name = ServerName::try_from(host.to_owned()).map_err(|_| {
        Fail::new(
            K::HostNotFound,
            format!("{host} is not a valid server name"),
        )
    })?;
    let mut conn = ClientConnection::new(config.clone(), name)
        .map_err(|e| Fail::new(K::Other, format!("TLS setup: {e}")))?;
    tcp.set_read_timeout(Some(options.connect_timeout))
        .map_err(|e| classify_io(&e))?;
    while conn.is_handshaking() {
        match conn.complete_io(&mut tcp) {
            Ok(_) => {}
            Err(e) => {
                let mut fail = classify_io(&e);
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    fail = Fail::new(
                        K::TlsUnavailable,
                        "the server closed the connection during the TLS handshake",
                    );
                }
                return Err(fail);
            }
        }
    }
    Ok(Box::new(StreamOwned::new(conn, tcp)))
}

/// The read end of a [`LineIo`]'s wake-up pipe and the handle that writes
/// to it.
struct WakePipe {
    read: WakeSocket,
    write: Arc<WakeSocket>,
}

impl WakePipe {
    fn new() -> Option<Self> {
        #[cfg(unix)]
        let (read, write) = WakeSocket::pair().ok()?;
        #[cfg(windows)]
        let (read, write) = {
            let read = WakeSocket::bind("127.0.0.1:0").ok()?;
            let write = WakeSocket::bind("127.0.0.1:0").ok()?;
            read.connect(write.local_addr().ok()?).ok()?;
            write.connect(read.local_addr().ok()?).ok()?;
            (read, write)
        };
        read.set_nonblocking(true).ok()?;
        write.set_nonblocking(true).ok()?;
        Some(WakePipe {
            read,
            write: Arc::new(write),
        })
    }

    fn drain(&self) {
        let mut sink = [0u8; 64];
        #[cfg(unix)]
        while matches!((&self.read).read(&mut sink), Ok(n) if n > 0) {}
        #[cfg(windows)]
        while matches!(self.read.recv(&mut sink), Ok(n) if n > 0) {}
    }
}

/// Wakes a [`LineIo`] that is waiting for the server: its current wait
/// ends as if it had timed out (`poll_line` answers `None`). Clonable,
/// cheap, callable from any thread; never blocks.
#[derive(Clone)]
pub struct Waker(Option<Arc<WakeSocket>>);

impl Waker {
    pub fn wake(&self) {
        if let Some(pipe) = &self.0 {
            // A full pipe already holds a pending wake-up.
            #[cfg(unix)]
            let _ = (&**pipe).write(&[1]);
            #[cfg(windows)]
            let _ = pipe.send(&[1]);
        }
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waker")
    }
}

enum Ready {
    /// The socket has data, an error or a hang-up: read it.
    Socket,
    /// The wake-up socket was written to.
    Woken,
    Timeout,
}

/// `poll(2)`, declared here rather than through a crate (one struct and one
/// call; the values below are the same on macOS and Linux).
#[cfg(unix)]
mod sys {
    use super::Ready;
    use std::os::fd::RawFd;
    use std::time::Duration;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x1;
    #[cfg(target_os = "linux")]
    type Nfds = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Nfds = std::ffi::c_uint;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
    }

    /// Sleep until `socket` or `wake` is readable, or `timeout` passes.
    pub fn wait(socket: RawFd, wake: Option<RawFd>, timeout: Duration) -> std::io::Result<Ready> {
        let mut fds = [
            PollFd {
                fd: socket,
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: wake.unwrap_or(-1),
                events: POLLIN,
                revents: 0,
            },
        ];
        let count: Nfds = if wake.is_some() { 2 } else { 1 };
        // Round up so a sub-millisecond rest is not a busy loop.
        let ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: `fds` is a valid array of `count` initialised `pollfd`s
        // that outlives the call.
        let n = unsafe { poll(fds.as_mut_ptr(), count, ms) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(Ready::Timeout);
            }
            return Err(e);
        }
        if n == 0 {
            return Ok(Ready::Timeout);
        }
        if wake.is_some() && fds[1].revents != 0 {
            return Ok(Ready::Woken);
        }
        Ok(Ready::Socket)
    }
}

#[cfg(windows)]
mod sys {
    use super::{Duration, RawSocket, Ready, io};
    use windows_sys::Win32::Networking::WinSock::{
        POLLRDNORM, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };

    pub fn wait(
        socket: RawSocket,
        wake: Option<RawSocket>,
        timeout: Duration,
    ) -> io::Result<Ready> {
        let entry = |fd| WSAPOLLFD {
            fd,
            events: POLLRDNORM,
            revents: 0,
        };
        let mut sockets = [
            entry(socket as usize),
            entry(wake.unwrap_or_default() as usize),
        ];
        let count = if wake.is_some() { 2 } else { 1 };
        let ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: `sockets` contains `count` initialized entries for the live sockets.
        let ready = unsafe { WSAPoll(sockets.as_mut_ptr(), count, ms) };
        if ready < 0 {
            // SAFETY: Read the Winsock error for the failed call on this thread.
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        if ready == 0 {
            return Ok(Ready::Timeout);
        }
        if wake.is_some() && sockets[1].revents != 0 {
            return Ok(Ready::Woken);
        }
        Ok(Ready::Socket)
    }
}

/// Buffered line reader/writer over a [`Wire`]. Partial input survives a
/// timed-out read, so a caller can poll (IDLE) without losing bytes.
pub struct LineIo {
    wire: Box<dyn Wire>,
    buf: Vec<u8>,
    io_timeout: Duration,
    cancel: Option<CancelToken>,
    pipe: Option<WakePipe>,
    /// Keeps `cancel` wired to the pipe.
    hook: Option<CancelHook>,
    wakeups: Arc<AtomicU64>,
}

thread_local! {
    static THREAD_WAKEUPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Waits that ended without data on **this thread** (see
/// [`LineIo::idle_wakeups`]); for tests and `--perf` probes that run a
/// connection on a thread of their own.
pub fn thread_idle_wakeups() -> u64 {
    THREAD_WAKEUPS.with(std::cell::Cell::get)
}

/// Longest single read once the socket is readable (a TLS record arriving
/// in pieces), and the polling slice when `poll(2)` cannot be used.
const POLL: Duration = Duration::from_millis(100);

impl LineIo {
    pub fn new(wire: Box<dyn Wire>, options: &IoOptions) -> Self {
        let mut io = LineIo {
            wire,
            buf: Vec::new(),
            io_timeout: options.io_timeout,
            cancel: None,
            pipe: None,
            hook: None,
            wakeups: Arc::new(AtomicU64::new(0)),
        };
        io.set_cancel(options.cancel.clone());
        io
    }

    pub fn set_cancel(&mut self, cancel: Option<CancelToken>) {
        self.hook = None;
        if let Some(token) = &cancel {
            let waker = self.waker();
            self.hook = Some(token.on_cancel(move || waker.wake()));
        }
        self.cancel = cancel;
    }

    /// A handle that ends the current (or next) wait early; see [`Waker`].
    /// The pipe behind it is made on first use (connections nobody can
    /// cancel or wake do not hold one).
    pub fn waker(&mut self) -> Waker {
        if self.pipe.is_none() {
            self.pipe = WakePipe::new();
        }
        Waker(self.pipe.as_ref().map(|p| p.write.clone()))
    }

    /// How many times a wait ended without data from the server (its
    /// timeout, a wake-up, a cancellation). An idle connection adds one
    /// per wait, not one per polling slice.
    pub fn idle_wakeups(&self) -> u64 {
        self.wakeups.load(Ordering::Relaxed)
    }

    /// The counter behind [`LineIo::idle_wakeups`], for observers on other
    /// threads.
    pub fn wakeup_counter(&self) -> Arc<AtomicU64> {
        self.wakeups.clone()
    }

    /// Give the stream back (STARTTLS upgrade). Buffered plain bytes are
    /// discarded on purpose: nothing sent before the handshake is trusted.
    pub fn into_wire(self) -> Box<dyn Wire> {
        self.wire
    }

    pub fn shutdown(&mut self) {
        self.wire.shutdown();
    }

    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    fn count_wakeup(&self) {
        self.wakeups.fetch_add(1, Ordering::Relaxed);
        THREAD_WAKEUPS.with(|c| c.set(c.get() + 1));
    }

    /// Read more bytes; `Ok(false)` when `wait` passed without any, or
    /// (with `wake_returns`) when the [`Waker`] was used.
    fn fill(&mut self, wait: Duration, wake_returns: bool) -> Result<bool, Fail> {
        use ConnectionErrorKind as K;
        let deadline = Instant::now() + wait;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if self.cancelled() {
                self.count_wakeup();
                return Err(Fail::new(K::Cancelled, ""));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            // Sleep in the kernel until there is something to read.
            #[cfg(unix)]
            let socket = self.wire.raw_fd();
            #[cfg(windows)]
            let socket = self.wire.raw_socket();
            if let Some(socket) = socket
                && !self.wire.buffered()
            {
                if left.is_zero() {
                    self.count_wakeup();
                    return Ok(false);
                }
                #[cfg(unix)]
                let wake = self.pipe.as_ref().map(|p| p.read.as_raw_fd());
                #[cfg(windows)]
                let wake = self.pipe.as_ref().map(|p| p.read.as_raw_socket());
                match sys::wait(socket, wake, left).map_err(|e| classify_io(&e))? {
                    Ready::Socket => {}
                    Ready::Woken => {
                        if let Some(pipe) = &self.pipe {
                            pipe.drain();
                        }
                        if wake_returns && !self.cancelled() {
                            self.count_wakeup();
                            return Ok(false);
                        }
                        continue;
                    }
                    Ready::Timeout => {
                        if Instant::now() >= deadline {
                            self.count_wakeup();
                            return Ok(false);
                        }
                        continue;
                    }
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let slice = left.min(POLL).max(Duration::from_millis(1));
            self.wire
                .set_read_timeout(Some(slice))
                .map_err(|e| classify_io(&e))?;
            match self.wire.read(&mut chunk) {
                Ok(0) => {
                    return Err(Fail::new(K::Unreachable, "connection closed by the server"));
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(true);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        self.count_wakeup();
                        return Ok(false);
                    }
                }
                Err(e) => return Err(classify_io(&e)),
            }
        }
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let end = self.buf.iter().position(|b| *b == b'\n')?;
        Some(self.buf.drain(..=end).collect())
    }

    /// One line including its line break; `None` when `wait` passed first
    /// or the [`Waker`] was used.
    pub fn poll_line(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, Fail> {
        self.next_line(wait, true)
    }

    fn next_line(&mut self, wait: Duration, wake_returns: bool) -> Result<Option<Vec<u8>>, Fail> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(line) = self.take_line() {
                return Ok(Some(line));
            }
            if self.buf.len() > 64 * 1024 * 1024 {
                return Err(Fail::protocol("line too long"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if !self.fill(left, wake_returns)? {
                return Ok(self.take_line());
            }
        }
    }

    pub fn read_line(&mut self) -> Result<Vec<u8>, Fail> {
        match self.next_line(self.io_timeout, false)? {
            Some(line) => Ok(line),
            None => Err(Fail::new(
                ConnectionErrorKind::Timeout,
                "the server stopped answering",
            )),
        }
    }

    pub fn read_exact(&mut self, len: usize) -> Result<Vec<u8>, Fail> {
        while self.buf.len() < len {
            if !self.fill(self.io_timeout, false)? {
                return Err(Fail::new(
                    ConnectionErrorKind::Timeout,
                    "the server stopped answering",
                ));
            }
        }
        Ok(self.buf.drain(..len).collect())
    }

    /// One IMAP unit: a line plus the literals it announces. With
    /// `server_side`, synchronising literals are acknowledged first.
    pub fn read_unit(&mut self, server_side: bool) -> Result<Vec<u8>, Fail> {
        let first = self.read_line()?;
        self.finish_unit(first, server_side)
    }

    /// Complete a unit whose first line was obtained with [`LineIo::poll_line`].
    pub fn finish_unit(&mut self, first: Vec<u8>, server_side: bool) -> Result<Vec<u8>, Fail> {
        let mut unit = first;
        let mut line_start = 0;
        while let Some((len, non_sync)) = crate::proto::trailing_literal(&unit[line_start..]) {
            if len > 64 * 1024 * 1024 {
                return Err(Fail::protocol("literal too large"));
            }
            if server_side && !non_sync {
                self.write_all(b"+ OK\r\n")?;
            }
            let data = self.read_exact(len)?;
            unit.extend_from_slice(&data);
            line_start = unit.len();
            let rest = self.read_line()?;
            unit.extend_from_slice(&rest);
        }
        Ok(unit)
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        self.wire
            .write_all(bytes)
            .and_then(|()| self.wire.flush())
            .map_err(|e| {
                let mut fail = classify_io(&e);
                if fail.kind == ConnectionErrorKind::Timeout {
                    fail.detail = "i/o: the server stopped reading".into();
                }
                fail
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_errors_map_to_the_taxonomy() {
        use ConnectionErrorKind as K;
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert_eq!(classify_io(&refused).kind, K::Unreachable);
        let timed_out = io::Error::from(io::ErrorKind::TimedOut);
        assert_eq!(classify_io(&timed_out).kind, K::Timeout);
        let cert = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName),
        );
        assert_eq!(classify_io(&cert).kind, K::CertificateInvalid);
        let not_tls = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType),
        );
        assert_eq!(classify_io(&not_tls).kind, K::TlsUnavailable);
    }

    #[test]
    fn failures_become_the_contract_errors() {
        use ConnectionErrorKind as K;
        let id = AccountId(3);
        let gmail = MailProvider::Gmail;
        assert!(matches!(
            Fail::new(K::WrongPassword, "x").into_error(gmail, id),
            Error::AuthRequired {
                account_id: Some(AccountId(3)),
                ..
            }
        ));
        assert!(matches!(
            Fail::new(K::ServerBusy, "x").into_error(gmail, id),
            Error::RateLimited { .. }
        ));
        assert!(matches!(
            Fail::new(K::Unreachable, "connection closed by the server").into_error(gmail, id),
            Error::Network(_)
        ));
        assert!(matches!(
            Fail::new(K::Timeout, "x").into_error(gmail, id),
            Error::Network(_)
        ));
        assert!(matches!(
            Fail::new(K::Cancelled, "").into_error(gmail, id),
            Error::Cancelled
        ));
        assert!(matches!(
            Fail::new(K::CertificateInvalid, "x").into_error(gmail, id),
            Error::Auth(_)
        ));
    }

    #[test]
    fn unknown_hosts_and_closed_ports_are_told_apart() {
        use ConnectionErrorKind as K;
        let options = IoOptions {
            connect_timeout: Duration::from_secs(3),
            ..Default::default()
        };
        // `.invalid` never resolves (RFC 6761).
        let err = connect_tcp("no-such-host.invalid", 993, &options).unwrap_err();
        assert_eq!(err.kind, K::HostNotFound);
        // A port nobody listens on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = connect_tcp("127.0.0.1", port, &options).unwrap_err();
        assert_eq!(err.kind, K::Unreachable);
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let err = connect_tcp(
            "127.0.0.1",
            port,
            &IoOptions {
                cancel: Some(cancelled),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, K::Cancelled);
    }
}
