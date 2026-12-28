//! Local-socket listener, plus an optional TCP listener (BMCP_TCP_LISTEN)
//! speaking the same framing and token handshake. Reader threads never touch
//! Python: they only push jobs on a queue that the main thread drains.

use bmcp_proto::{
    BridgeMsg, ClientMsg, ExecPolicy, FailKind, Failure, HELLO_MAX_FRAME, Hello, HelloAck, Op,
    PROTO_VERSION, TCP_LISTEN_ENV, read_frame, read_frame_limited, socket_name, write_frame,
};
use crossbeam_channel::{Receiver, Sender};
use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A client connection over either transport.
pub enum Wire {
    Local(Stream),
    Tcp(TcpStream),
}

impl Read for &Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match *self {
            Wire::Local(s) => (&*s).read(buf),
            Wire::Tcp(s) => (&*s).read(buf),
        }
    }
}

impl Write for &Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match *self {
            Wire::Local(s) => (&*s).write(buf),
            Wire::Tcp(s) => (&*s).write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match *self {
            Wire::Local(s) => (&*s).flush(),
            Wire::Tcp(s) => (&*s).flush(),
        }
    }
}

/// A TCP peer has this long to authenticate before it is dropped.
/// The whole TCP handshake must finish within this time.
const TCP_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// A peer that stops reading for this long is dropped instead of freezing the
/// main thread, which sends the replies.
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Connections allowed to sit in the handshake at once.
const MAX_HANDSHAKES: usize = 32;

pub struct Conn {
    pub id: u64,
    stream: Arc<Wire>,
    write: Mutex<()>,
    pub policy: ExecPolicy,
    pub read_only: bool,
    alive: AtomicBool,
}

impl Conn {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn send(&self, msg: &BridgeMsg) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let sent = match write_frame(&mut &*self.stream, msg) {
            // Too big to frame: nothing was written, so the connection is fine.
            // Tell the client why instead of leaving it waiting for a reply.
            Err(bmcp_proto::ProtoError::TooLarge(size)) => match msg {
                BridgeMsg::Done { id, .. } => write_frame(
                    &mut &*self.stream,
                    &BridgeMsg::Done {
                        id: *id,
                        result: Err(Failure::new(
                            FailKind::Invalid,
                            format!(
                                "the reply is {} MiB, over the {} MiB limit; ask for less (a smaller range, fewer objects)",
                                size >> 20,
                                bmcp_proto::MAX_FRAME >> 20
                            ),
                        )),
                    },
                ),
                BridgeMsg::Progress { .. } => Ok(()),
            },
            other => other,
        };
        if sent.is_err() {
            self.alive.store(false, Ordering::Relaxed);
        }
    }

    pub fn progress(&self, id: u64, fraction: f32, message: impl Into<String>) {
        self.send(&BridgeMsg::Progress {
            id,
            fraction,
            message: message.into(),
        });
    }
}

pub struct Job {
    /// When the request came off the socket.
    pub queued: Instant,
    pub id: u64,
    pub op: Op,
    pub conn: Arc<Conn>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobKey {
    pub conn: u64,
    pub id: u64,
}

#[derive(Default)]
struct Jobs {
    /// Keys the main thread has yet to pick up, with their cancellation flags.
    queued: HashMap<JobKey, bool>,
    running: Option<JobKey>,
    /// The running job is saving its undo step or rolling back: a cancel is
    /// only noted, nothing is raised.
    shielded: bool,
}

pub struct Shared {
    pub token: String,
    pub pipe: String,
    /// Bound address of the TCP listener, when enabled.
    pub tcp: Option<SocketAddr>,
    pub blender_version: String,
    pub headless: bool,
    queue: Sender<Job>,
    pub shutdown: AtomicBool,
    pub connections: AtomicUsize,
    /// Connections that have not finished the handshake yet.
    handshaking: AtomicUsize,
    pub ever_connected: AtomicBool,
    pub last_disconnect: Mutex<Option<Instant>>,
    jobs: Mutex<Jobs>,
    /// True once the running job was asked to stop; native loops poll it.
    pub cancel: AtomicBool,
    next_conn: AtomicU64,
}

impl Shared {
    fn enqueue(&self, job: Job) -> bool {
        let key = JobKey {
            conn: job.conn.id,
            id: job.id,
        };
        let mut jobs = crate::runtime::lock(&self.jobs);
        jobs.queued.insert(key, false);
        if self.queue.send(job).is_err() {
            jobs.queued.remove(&key);
            return false;
        }
        true
    }

    // The main thread calls these with the GIL released. An interrupt holds
    // the same lock while acquiring the GIL, so it cannot reach the next job.
    pub fn begin(&self, key: JobKey, conn: &Conn) -> bool {
        let mut jobs = crate::runtime::lock(&self.jobs);
        if jobs.queued.remove(&key).unwrap_or(true) || !conn.is_alive() {
            return false;
        }
        self.cancel.store(false, Ordering::SeqCst);
        jobs.running = Some(key);
        jobs.shielded = false;
        true
    }

    pub fn finish(&self) {
        crate::runtime::lock(&self.jobs).running = None;
    }

    /// Turns the shield of the running job on or off (see runtime::shield) and
    /// says whether a cancel came before. Called with the GIL released, too.
    pub fn set_shield(&self, on: bool) -> bool {
        let mut jobs = crate::runtime::lock(&self.jobs);
        jobs.shielded = on;
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn interrupt(&self, key: JobKey, cancelled: bool) {
        let mut jobs = crate::runtime::lock(&self.jobs);
        if self.note_interrupt(&mut jobs, key, cancelled) {
            crate::runtime::raise_interrupt();
        }
    }

    /// Notes a cancel; true when the running job is to be interrupted as well.
    fn note_interrupt(&self, jobs: &mut Jobs, key: JobKey, cancelled: bool) -> bool {
        if jobs.running == Some(key) {
            if cancelled {
                self.cancel.store(true, Ordering::SeqCst);
            }
            return !jobs.shielded;
        }
        if cancelled && let Some(flag) = jobs.queued.get_mut(&key) {
            *flag = true;
        }
        false
    }
}

pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| io::Error::other(format!("OS random source: {e}")))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct Started {
    pub shared: Arc<Shared>,
    pub rx: Receiver<Job>,
}

/// Binds the TCP listener asked for by BMCP_TCP_LISTEN, if any.
fn tcp_listener() -> io::Result<Option<TcpListener>> {
    let Some(addr) = std::env::var(TCP_LISTEN_ENV)
        .ok()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    let listener = TcpListener::bind(&addr).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("{TCP_LISTEN_ENV}: cannot listen on {addr}: {e}"),
        )
    })?;
    let bound = listener.local_addr()?;
    if !bound.ip().is_loopback() {
        eprintln!(
            "rust-blender-mcp bridge: listening on {bound} beyond this machine; the token is the only protection and travels unencrypted, prefer an SSH tunnel to a loopback address"
        );
    }
    Ok(Some(listener))
}

/// Accepts connections forever, one thread each, until shutdown.
fn accept_loop<S>(
    sh: Arc<Shared>,
    incoming: impl Iterator<Item = io::Result<S>>,
    wrap: fn(S) -> io::Result<Wire>,
) {
    for incoming in incoming {
        if sh.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let Ok(wire) = incoming.and_then(wrap) else {
            continue;
        };
        if sh.handshaking.fetch_add(1, Ordering::SeqCst) >= MAX_HANDSHAKES {
            sh.handshaking.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let slot = HandshakeSlot(Some(sh.clone()));
        let sh = sh.clone();
        let _ = std::thread::Builder::new()
            .name("bmcp-conn".into())
            .spawn(move || {
                if let Err(e) = serve(wire, sh, slot) {
                    eprintln!("rust-blender-mcp bridge: connection error: {e}");
                }
            });
    }
}

fn wrap_tcp(stream: TcpStream) -> io::Result<Wire> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(TCP_HELLO_TIMEOUT))?;
    stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT))?;
    Ok(Wire::Tcp(stream))
}

/// Counts a connection as handshaking until it is authenticated or dropped.
struct HandshakeSlot(Option<Arc<Shared>>);

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        if let Some(sh) = self.0.take() {
            sh.handshaking.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Reads a TCP stream until a fixed deadline, so a peer cannot hold the
/// handshake open by sending one byte at a time.
struct Deadline<'a> {
    tcp: &'a TcpStream,
    until: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self
            .until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
        self.tcp.set_read_timeout(Some(left))?;
        (&*self.tcp).read(buf)
    }
}

pub fn start(blender_version: String, headless: bool) -> io::Result<Started> {
    let pipe = format!("bmcp-{}-{}", std::process::id(), random_hex(6)?);
    let tcp = tcp_listener()?;
    let listener = ListenerOptions::new()
        .name(socket_name(&pipe)?)
        .create_sync()?;
    let (queue, rx) = crossbeam_channel::unbounded();
    let shared = Arc::new(Shared {
        token: random_hex(32)?,
        pipe,
        tcp: match &tcp {
            Some(l) => Some(l.local_addr()?),
            None => None,
        },
        blender_version,
        headless,
        queue,
        shutdown: AtomicBool::new(false),
        connections: AtomicUsize::new(0),
        handshaking: AtomicUsize::new(0),
        ever_connected: AtomicBool::new(false),
        last_disconnect: Mutex::new(None),
        jobs: Mutex::new(Jobs::default()),
        cancel: AtomicBool::new(false),
        next_conn: AtomicU64::new(1),
    });
    let sh = shared.clone();
    std::thread::Builder::new()
        .name("bmcp-accept".into())
        .spawn(move || accept_loop(sh, listener.incoming(), |s| Ok(Wire::Local(s))))?;
    if let Some(tcp) = tcp {
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("bmcp-accept-tcp".into())
            .spawn(move || accept_loop(sh, tcp.incoming(), wrap_tcp))?;
    }
    Ok(Started { shared, rx })
}

/// Unblocks the accept loops after the shutdown flag is set.
pub fn poke(shared: &Shared) {
    if let Ok(name) = socket_name(&shared.pipe) {
        let _ = Stream::connect(name);
    }
    if let Some(mut addr) = shared.tcp {
        if addr.ip().is_unspecified() {
            addr.set_ip(match addr {
                SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
    }
}

fn serve(
    stream: Wire,
    sh: Arc<Shared>,
    mut slot: HandshakeSlot,
) -> Result<(), bmcp_proto::ProtoError> {
    let hello: Hello = match &stream {
        Wire::Tcp(tcp) => read_frame_limited(
            &mut Deadline {
                tcp,
                until: Instant::now() + TCP_HELLO_TIMEOUT,
            },
            HELLO_MAX_FRAME,
        )?,
        Wire::Local(_) => read_frame_limited(&mut &stream, HELLO_MAX_FRAME)?,
    };
    let error = if hello.proto != PROTO_VERSION {
        Some(format!(
            "protocol mismatch: bridge speaks v{PROTO_VERSION}, client v{}; reinstall the extension",
            hello.proto
        ))
    } else if !constant_time_eq(hello.token.as_bytes(), sh.token.as_bytes()) {
        Some("bad token".to_string())
    } else {
        None
    };
    let ok = error.is_none();
    // An unauthenticated peer learns nothing about this Blender.
    let ack = if ok {
        HelloAck {
            ok,
            error,
            blender_version: sh.blender_version.clone(),
            bridge_version: env!("CARGO_PKG_VERSION").into(),
            headless: sh.headless,
            pid: std::process::id(),
            capabilities: bmcp_proto::BRIDGE_CAPABILITIES
                .iter()
                .map(|c| c.to_string())
                .collect(),
        }
    } else {
        HelloAck {
            ok,
            error,
            blender_version: String::new(),
            bridge_version: env!("CARGO_PKG_VERSION").into(),
            headless: false,
            pid: 0,
            capabilities: Vec::new(),
        }
    };
    write_frame(&mut &stream, &ack)?;
    if !ok {
        return Ok(());
    }
    slot.0.take().inspect(|sh| {
        sh.handshaking.fetch_sub(1, Ordering::SeqCst);
    });
    if let Wire::Tcp(tcp) = &stream {
        // Authenticated: requests may now be far apart.
        tcp.set_read_timeout(None)?;
    }
    let stream = Arc::new(stream);
    let mut rx = &*stream;
    let conn = Arc::new(Conn {
        id: sh.next_conn.fetch_add(1, Ordering::Relaxed),
        stream: stream.clone(),
        write: Mutex::new(()),
        policy: hello.policy,
        read_only: hello.read_only,
        alive: AtomicBool::new(true),
    });
    sh.connections.fetch_add(1, Ordering::SeqCst);
    sh.ever_connected.store(true, Ordering::SeqCst);

    loop {
        match read_frame::<_, ClientMsg>(&mut rx) {
            Ok(ClientMsg::Request { id, op }) => {
                if !sh.enqueue(Job {
                    queued: Instant::now(),
                    id,
                    op,
                    conn: conn.clone(),
                }) {
                    break;
                }
            }
            Ok(ClientMsg::Cancel { id }) => {
                let key = JobKey { conn: conn.id, id };
                sh.interrupt(key, true);
            }
            Err(_) => break,
        }
    }
    conn.alive.store(false, Ordering::Relaxed);
    sh.connections.fetch_sub(1, Ordering::SeqCst);
    *sh.last_disconnect.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: JobKey = JobKey { conn: 1, id: 1 };
    const QUEUED: JobKey = JobKey { conn: 1, id: 2 };

    /// One job running and one waiting, without a listener or Python.
    fn shared() -> Shared {
        Shared {
            token: String::new(),
            pipe: String::new(),
            tcp: None,
            blender_version: String::new(),
            headless: true,
            queue: crossbeam_channel::unbounded().0,
            shutdown: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            handshaking: AtomicUsize::new(0),
            ever_connected: AtomicBool::new(false),
            last_disconnect: Mutex::new(None),
            jobs: Mutex::new(Jobs {
                queued: HashMap::from([(QUEUED, false)]),
                running: Some(RUNNING),
                shielded: false,
            }),
            cancel: AtomicBool::new(false),
            next_conn: AtomicU64::new(1),
        }
    }

    fn raises(sh: &Shared, key: JobKey, cancelled: bool) -> bool {
        sh.note_interrupt(&mut sh.jobs.lock().unwrap(), key, cancelled)
    }

    #[test]
    fn a_shielded_job_is_told_of_a_cancel_but_not_interrupted() {
        let sh = shared();
        assert!(!sh.set_shield(true), "no cancel yet");
        assert!(!raises(&sh, RUNNING, false), "the watchdog");
        assert!(!sh.cancel.load(Ordering::SeqCst));
        assert!(!raises(&sh, RUNNING, true), "a cancel");
        assert!(sh.cancel.load(Ordering::SeqCst), "the batch still sees it");

        sh.set_shield(false);
        assert!(raises(&sh, RUNNING, true));
        assert!(raises(&sh, RUNNING, false));
    }

    #[test]
    fn the_shield_reports_a_cancel_that_came_before_it() {
        let sh = shared();
        assert!(raises(&sh, RUNNING, true));
        assert!(sh.set_shield(true));
    }

    #[test]
    fn a_waiting_job_is_marked_and_the_running_one_left_alone() {
        let sh = shared();
        sh.set_shield(true);
        assert!(!raises(&sh, QUEUED, true));
        assert!(sh.jobs.lock().unwrap().queued[&QUEUED]);
        assert!(!sh.cancel.load(Ordering::SeqCst));
    }
}
