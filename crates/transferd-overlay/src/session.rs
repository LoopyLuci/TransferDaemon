//! One peer's session: the routes to it, the streams over those routes, and the tick that keeps
//! them moving.
//!
//! A session owns a set of [`Link`]s and a [`Mux`]. Everything that decides where bytes go
//! happens here:
//!
//! * **Best route per flow.** An interactive stream is pinned to the cheapest live route, so its
//!   frames take one predictable path.
//! * **Failover mid-stream.** When a route dies, the unacknowledged frames are re-sent over the
//!   next-best route. Because every data frame carries `(stream, seq)`, the peer reassembles
//!   them into the same byte stream: the application's TCP connection is never interrupted or
//!   reset by a route change — the missing bytes simply arrive over a different path.
//! * **Striping.** A bulk stream is split across the live routes, weighted by measured
//!   throughput, so one slow path does not become the ceiling on a transfer.
//! * **Flow control.** Every stream advertises a window, so a slow reader stops being sent to
//!   rather than filling the peer's memory.
//! * **Congestion control.** Every route has its own window, round-trip estimate and
//!   retransmission timeout (see [`crate::cc`]). Data waits in the session when a route's window
//!   is full or its pacing says not yet, and goes out when an acknowledgement frees room.
//!
//! The session runs in one task that owns all of its mutable state, so no lock is ever held
//! across an `await`. It is driven by two inputs: a command channel and a 20 ms tick.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::cc::{self, RouteCc};
use crate::error::{OverlayError, Result};
use crate::link::{Link, RouteKind};
use crate::mux::{Mux, OutFrame, StreamId};
use crate::protocol::{
    self, kind, Ack, Close, CtrlAck, Data, Frame, Hello, HelloAck, Open, OpenErr, OpenOk, Ping,
    Pong, PunchMsg, ReplayWindow, RouteReport, Routes, Window, CONTROL_WINDOW,
};

/// How often the session ticks.
pub const TICK: Duration = Duration::from_millis(20);

/// How often the prober pings each route.
pub const PROBE_EVERY: Duration = Duration::from_millis(1000);

/// How long an unanswered ping may wait before it counts as missed (a multiple of this).
pub const RESEND_AFTER: Duration = Duration::from_millis(400);

/// The most frames one reported range is believed to span.
const MAX_SACK_SPAN: u64 = 1024;

/// How many ranges of frames beyond a gap an acknowledgement reports.
const SACK_RANGES: usize = 4;

/// Duplicate acknowledgements in a row that show a frame was lost without waiting for its timeout.
const DUP_ACKS: u32 = 3;

/// Unanswered pings in a row before a route counts as down: one lost datagram is not an outage.
const MISSES_DOWN: u32 = 3;

/// How long a control frame waits for its receipt before it goes out again.
pub const CTRL_RESEND: Duration = Duration::from_millis(300);

/// How long a control frame is resent before the peer is taken to be gone.
const CTRL_GIVE_UP: Duration = Duration::from_secs(60);

/// How long `open` waits for the peer to accept or refuse a stream.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// How long `close` waits for the peer to acknowledge what was written before it resets the stream instead.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// How many cleanly ended streams a session remembers, so a read on one of them is the end and not an error.
const ENDED_KEPT: usize = 1024;

/// A frame this big or bigger is treated as bulk: striped across routes rather than pinned.
const BULK_THRESHOLD: usize = 4096;

/// What the session tells the node when something happens.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// The peer's hello arrived (the first, or a later one announcing its services), with its
    /// extension bytes.
    Hello {
        peer: String,
        name: String,
        ext: Vec<u8>,
    },
    /// The peer answered our hello and the session is up.
    Ready {
        peer: String,
        version: u16,
        services: Vec<protocol::ServiceInfo>,
    },
    /// The peer refused us (no common protocol version, or an identity mismatch).
    Refused { peer: String, reason: String },
    /// A route to this peer changed state.
    RouteChanged {
        peer: String,
        kind: RouteKind,
        up: bool,
    },
    /// The peer wants to open a stream to one of our services. The node answers with
    /// `SessionCommand::Authorize`, which is where the ACL is enforced: nothing is accepted
    /// before that, so an unauthorised peer never reaches a local socket.
    OpenRequest {
        peer: String,
        stream: StreamId,
        service: String,
    },
    /// The peer sent its side of a hole-punch exchange (request or answer).
    Punch { peer: String, msg: PunchMsg },
    /// The session went away.
    Down { peer: String, reason: String },
}

/// What we know about a peer once its hello is answered.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub node_id: String,
    pub name: String,
    pub version: u16,
    pub services: Vec<protocol::ServiceInfo>,
}

/// Something the application asked the session to do.
pub enum SessionCommand {
    /// Open a stream to one of the peer's services.
    Open {
        service: String,
        reply: mpsc::Sender<Result<StreamId>>,
    },
    /// Queue bytes for a stream.
    Send {
        stream: StreamId,
        bytes: Vec<u8>,
        fin: bool,
    },
    /// Take whatever the peer has sent on a stream.
    Recv {
        stream: StreamId,
        reply: mpsc::Sender<Result<Option<Vec<u8>>>>,
    },
    /// Wait until everything written to a stream is acknowledged, its end included. The reply says whether it was.
    Flush {
        stream: StreamId,
        reply: mpsc::Sender<bool>,
    },
    /// Close a stream and tell the peer why. `closed` is the normal end; any other code is an error for the peer's reader.
    Close {
        stream: StreamId,
        code: String,
        reason: String,
    },
    /// Add a route discovered after the session came up (a hole punch, a LAN address).
    AddLink { link: Arc<dyn Link> },
    /// Allow or refuse a stream the peer asked for.
    Authorize {
        stream: StreamId,
        service: String,
        ok: bool,
        reason: String,
    },
    /// Tell the peer what we expose now (after an expose or unexpose): a fresh hello, which the
    /// peer answers like any other and uses to update what it knows about us.
    Advertise {
        services: Vec<protocol::ServiceInfo>,
    },
    /// Send our side of a hole-punch exchange (only when the agreed version carries it).
    Punch { msg: PunchMsg },
    /// Stop the session.
    Shutdown,
}

/// Whether any of these routes is up. Nothing measured yet counts as usable: the session has only
/// just been made.
pub(crate) fn routes_usable(routes: &[protocol::RouteReport]) -> bool {
    routes.is_empty() || routes.iter().any(|r| r.active)
}

/// The sending half of a session: the handle the rest of the node uses to talk to it.
pub struct SessionHandle {
    pub peer_node_id: String,
    /// The peer's display name: the one it was given, then the one its hello announces. Shared with the session.
    peer_name: Arc<parking_lot::RwLock<String>>,
    commands: mpsc::Sender<SessionCommand>,
    /// The services the peer advertised, refreshed on every hello.
    pub services: Arc<parking_lot::RwLock<Vec<protocol::ServiceInfo>>>,
    /// The routes this session measures, shared so `overlay.peers` can read them cheaply.
    routes: Arc<parking_lot::RwLock<Vec<protocol::RouteReport>>>,
    /// The agreed protocol version.
    version: Arc<parking_lot::RwLock<u16>>,
}

impl Clone for SessionHandle {
    fn clone(&self) -> Self {
        Self {
            peer_node_id: self.peer_node_id.clone(),
            peer_name: self.peer_name.clone(),
            commands: self.commands.clone(),
            services: self.services.clone(),
            routes: self.routes.clone(),
            version: self.version.clone(),
        }
    }
}

impl SessionHandle {
    /// The peer's display name.
    pub fn peer_name(&self) -> String {
        self.peer_name.read().clone()
    }

    /// Open a stream to a service the peer exposes. Returns once the peer has accepted it (its
    /// access list and rate limit said yes), or with the peer's reason for refusing.
    pub async fn open(&self, service: &str) -> Result<StreamId> {
        let (reply, mut rx) = mpsc::channel(1);
        self.commands
            .send(SessionCommand::Open {
                service: service.to_string(),
                reply,
            })
            .await
            .map_err(|_| self.gone())?;
        match tokio::time::timeout(OPEN_TIMEOUT, rx.recv()).await {
            Ok(answer) => answer.ok_or_else(|| self.gone())?,
            Err(_) => Err(OverlayError::Unreachable {
                node: self.peer_node_id.clone(),
            }),
        }
    }

    /// Queue bytes for a stream. The stream's window decides how much actually moves; the rest
    /// waits for a `Window` frame, which is where backpressure lands.
    pub async fn send(&self, stream: StreamId, bytes: Vec<u8>, fin: bool) -> Result<()> {
        self.commands
            .send(SessionCommand::Send { stream, bytes, fin })
            .await
            .map_err(|_| self.gone())
    }

    /// Wait for what the peer sends on a stream. `Ok(None)` is the end of the stream: the peer's FIN, a CLOSE with
    /// code `closed`, or our own clean close. An `Err` means the stream ended with an error (it was reset, or
    /// refused), or the session ended before the stream did. Bytes delivered before an error are returned first.
    pub async fn recv(&self, stream: StreamId) -> Result<Option<Vec<u8>>> {
        let (reply, mut rx) = mpsc::channel(1);
        self.commands
            .send(SessionCommand::Recv { stream, reply })
            .await
            .map_err(|_| self.gone())?;
        match rx.recv().await {
            Some(outcome) => outcome,
            // The loop ended with this read still waiting, so no end was sent for the stream.
            None => Err(OverlayError::Closed(format!(
                "the session with {} ended before stream {} did",
                self.peer_node_id, stream.0
            ))),
        }
    }

    /// Close a stream the way it should end: every byte written so far is delivered first, then the peer reads the
    /// end. If that cannot be done within [`FLUSH_TIMEOUT`], the stream is reset instead, so the peer's reader gets
    /// an error rather than a clean end.
    pub async fn close(&self, stream: StreamId) {
        let (code, reason) = if self.flush(stream).await {
            ("closed", "")
        } else {
            ("reset", "the stream could not be flushed in time")
        };
        self.close_now(stream, code, reason).await;
    }

    /// Close a stream at once, without waiting for what was written to reach the peer. `closed` is the normal end;
    /// any other code makes the peer's reader fail.
    pub async fn close_now(&self, stream: StreamId, code: &str, reason: &str) {
        let _ = self
            .commands
            .send(SessionCommand::Close {
                stream,
                code: code.to_string(),
                reason: reason.to_string(),
            })
            .await;
    }

    /// Wait until the peer has acknowledged everything written to the stream, or [`FLUSH_TIMEOUT`] passes.
    async fn flush(&self, stream: StreamId) -> bool {
        let (reply, mut rx) = mpsc::channel(1);
        if self
            .commands
            .send(SessionCommand::Flush { stream, reply })
            .await
            .is_err()
        {
            return false;
        }
        matches!(
            tokio::time::timeout(FLUSH_TIMEOUT, rx.recv()).await,
            Ok(Some(true))
        )
    }

    /// Add a route discovered after the session came up.
    pub async fn add_link(&self, link: Arc<dyn Link>) {
        let _ = self.commands.send(SessionCommand::AddLink { link }).await;
    }

    /// Answer a stream the peer asked for. This is where the ACL decision reaches the wire.
    pub async fn authorize(
        &self,
        stream: StreamId,
        service: String,
        ok: bool,
        reason: String,
    ) -> Result<()> {
        self.commands
            .send(SessionCommand::Authorize {
                stream,
                service,
                ok,
                reason,
            })
            .await
            .map_err(|_| self.gone())
    }

    /// Re-announce what we expose.
    pub async fn advertise(&self, services: Vec<protocol::ServiceInfo>) {
        let _ = self
            .commands
            .send(SessionCommand::Advertise { services })
            .await;
    }

    /// Send our side of a hole-punch exchange. Refused when the session did not agree on a
    /// version that carries it: an older peer would never acknowledge the frame.
    pub async fn send_punch(&self, msg: protocol::PunchMsg) -> Result<()> {
        if self.version() < protocol::VERSION_PUNCH {
            return Err(OverlayError::protocol(
                "the peer's protocol version has no hole punching",
            ));
        }
        self.commands
            .send(SessionCommand::Punch { msg })
            .await
            .map_err(|_| self.gone())
    }

    /// Stop the session.
    pub async fn shutdown(&self) {
        let _ = self.commands.send(SessionCommand::Shutdown).await;
    }

    /// Whether the session can still carry traffic.
    pub fn is_live(&self) -> bool {
        !self.commands.is_closed()
    }

    /// Whether the session can carry traffic now: its loop runs and a route is up. A session whose
    /// routes have all closed is over for the peer even while its loop still runs, so a call dials
    /// again instead of waiting on it.
    pub fn is_usable(&self) -> bool {
        self.is_live() && routes_usable(&self.routes.read())
    }

    /// A handle that was never connected: used for peers we know but have not dialled yet.
    pub fn detached(node_id: String, commands: mpsc::Sender<SessionCommand>) -> Self {
        Self {
            peer_node_id: node_id,
            peer_name: Arc::new(parking_lot::RwLock::new(String::new())),
            commands,
            services: Arc::new(parking_lot::RwLock::new(Vec::new())),
            routes: Arc::new(parking_lot::RwLock::new(Vec::new())),
            version: Arc::new(parking_lot::RwLock::new(0)),
        }
    }

    /// The routes this session measures, for `overlay.peers`.
    pub fn routes(&self) -> Vec<crate::protocol::RouteReport> {
        self.routes.read().clone()
    }

    /// Wait until the peer has answered our hello (so what it offers is known), at most `limit`.
    /// False when it did not in time.
    pub async fn ready(&self, limit: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while self.version() == 0 {
            if !self.is_live() || tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    /// The agreed protocol version, or 0 while the session is still negotiating.
    pub fn version(&self) -> u16 {
        *self.version.read()
    }

    /// A single number for "how good is this session's best route": milliseconds of estimated
    /// completion time. Lower is better, so a group can be placed by quality.
    pub fn route_quality(&self) -> f64 {
        self.routes
            .read()
            .iter()
            .filter(|r| r.active)
            .map(|r| r.rtt_ms + r.loss * 500.0)
            .fold(f64::INFINITY, f64::min)
    }

    fn gone(&self) -> OverlayError {
        OverlayError::Closed(format!("the session with {} is gone", self.peer_node_id))
    }
}

struct PendingRead(mpsc::Sender<Result<Option<Vec<u8>>>>);

/// The error a reader gets when a stream ends with one: what happened, and on which stream with which peer.
fn stream_error(peer: &str, stream: u64, why: impl Into<String>) -> OverlayError {
    OverlayError::Closed(format!("stream {stream} with {peer}: {}", why.into()))
}

/// A data frame on the wire.
struct InFlight {
    route: u32,
    cost: u64,
    sent_at: Instant,
    /// A resend: its acknowledgement says nothing about the round trip.
    retx: bool,
}

/// Bytes the application asked to send that have not gone out yet.
#[derive(Default)]
struct WriteQueue {
    chunks: std::collections::VecDeque<Vec<u8>>,
    /// The application said this was the last write for the stream.
    fin: bool,
}

struct Session {
    peer_node_id: String,
    links: Vec<Arc<dyn Link>>,
    wake: Arc<tokio::sync::Notify>,
    mux: Mux,
    /// When each route was last probed.
    last_probe: HashMap<u32, Instant>,
    /// Congestion and timing state, per route.
    cc: HashMap<u32, RouteCc>,
    /// Every data frame on the wire and not yet acknowledged, keyed by `(stream, seq)`.
    inflight: std::collections::BTreeMap<(u64, u64), InFlight>,
    /// Frames the streams released that no route has room for yet, oldest first.
    outbox: std::collections::VecDeque<OutFrame>,
    /// Frames given up on and waiting to go out again, with the route that lost them.
    retx_queue: std::collections::VecDeque<(OutFrame, u32)>,
    /// The frames in `retx_queue`, so an acknowledgement can cancel the resend.
    retx_pending: std::collections::HashSet<(u64, u64)>,
    /// The last cumulative acknowledgement per stream and how often it repeated.
    dup_acks: HashMap<u64, (u64, u32)>,
    /// Per stream, the sequence number one past the newest frame on the wire when a loss was
    /// found: an acknowledgement that stops short of it is a partial one, and the frame it stops
    /// at was lost too (NewReno), so it is resent now instead of after its timeout.
    recover: HashMap<u64, u64>,
    /// Per stream, the highest sequence number the peer reported having beyond a gap.
    high_sack: HashMap<u64, u64>,
    /// When an acknowledgement (any, a repeated one too) last came in for each stream.
    last_ack: HashMap<u64, Instant>,
    /// When pacing next lets a waiting frame go.
    pace_at: Option<Instant>,
    /// Which route each open ping went out on, so the answer is credited to the right one.
    pings: HashMap<u64, (u32, Instant)>,
    /// Pings in a row a route has not answered; it is down after [`MISSES_DOWN`].
    misses: HashMap<u32, u32>,
    /// Receives still waiting for data.
    pending_reads: HashMap<u64, PendingRead>,
    /// Bytes written by the application that the window has not let out yet, per stream. This
    /// is where backpressure lives: nothing is dropped, it waits for credit.
    write_queue: HashMap<u64, WriteQueue>,
    /// Streams a peer asked for that the node has not answered yet.
    pending_opens: HashMap<u64, String>,
    /// Streams we asked for, waiting for the peer's OPEN_OK or OPEN_ERR.
    awaiting_open: HashMap<u64, (String, mpsc::Sender<Result<StreamId>>)>,
    /// Flushes waiting for the peer to acknowledge a stream's writes (see `SessionCommand::Flush`).
    flushing: HashMap<u64, Vec<mpsc::Sender<bool>>>,
    /// Streams this side closed cleanly, oldest first, at most [`ENDED_KEPT`].
    ended_streams: std::collections::VecDeque<u64>,
    /// The services the peer advertised.
    services: Vec<protocol::ServiceInfo>,
    /// What we tell the peer about ourselves, in our hello and in an answer to theirs.
    local: Hello,
    /// Control frames sent and not yet receipted: (frame, first sent, last sent).
    ctrl_unacked: std::collections::BTreeMap<u64, (Frame, Instant, Instant)>,
    /// Control frames received, by frame `seq`, so a resent one is acted on once. A window of
    /// [`CONTROL_WINDOW`] sequence numbers (PROTOCOL.md §5). Frame numbers advance with every data
    /// frame, so the window is measured in numbers, not in control frames.
    ctrl_seen: ReplayWindow,
    /// The nonce of the last hello the peer sent: a new one means the peer restarted (see `note_peer_hello`).
    peer_hello_nonce: Option<[u8; 16]>,
    version: u8,
    frame_seq: u64,
    ready: bool,
    stopped: bool,
    events: mpsc::UnboundedSender<SessionEvent>,
    handle_services: Arc<parking_lot::RwLock<Vec<protocol::ServiceInfo>>>,
    handle_name: Arc<parking_lot::RwLock<String>>,
    handle_routes: Arc<parking_lot::RwLock<Vec<protocol::RouteReport>>>,
    handle_version: Arc<parking_lot::RwLock<u16>>,
}

/// Start a session over `links` and return the handle.
///
/// The first frame is a [`Hello`] advertising this build's whole supported version range; the
/// peer's [`HelloAck`] fixes the version for the session (see `docs/PROTOCOL.md`).
/// Who a session is with and what we tell it about ourselves.
pub struct SessionSetup {
    pub peer_node_id: String,
    pub peer_name: String,
    pub identity: crate::identity::NodeIdentity,
    /// The services we expose, for our hello.
    pub services: Vec<protocol::ServiceInfo>,
    /// The highest protocol version to offer.
    pub max_version: u8,
    /// Our hello's extension bytes (`protocol::HelloExt`).
    pub ext: Vec<u8>,
}

pub async fn spawn(
    setup: SessionSetup,
    links: Vec<Arc<dyn Link>>,
    events: mpsc::UnboundedSender<SessionEvent>,
) -> SessionHandle {
    let SessionSetup {
        peer_node_id,
        peer_name,
        identity,
        services,
        max_version,
        ext,
    } = setup;
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(64);
    let shared_services = Arc::new(parking_lot::RwLock::new(Vec::new()));
    let routes = Arc::new(parking_lot::RwLock::new(Vec::new()));
    let version = Arc::new(parking_lot::RwLock::new(0u16));
    let peer_name_shared = Arc::new(parking_lot::RwLock::new(peer_name));
    let handle = SessionHandle {
        peer_node_id: peer_node_id.clone(),
        peer_name: peer_name_shared.clone(),
        commands: cmd_tx,
        services: shared_services.clone(),
        routes: routes.clone(),
        version: version.clone(),
    };
    let hello = Hello {
        min_version: protocol::VERSION_MIN,
        max_version: max_version as u16,
        node_id: identity.node_id().to_string(),
        name: identity.name().to_string(),
        services,
        ext,
        nonce: random_nonce(),
    };
    // The two ends allocate stream ids from different halves, decided by who has the lower id.
    let odd = identity.node_id() < peer_node_id.as_str();
    // Links wake the session when a frame arrives; the tick is only for probes and resends.
    let wake = Arc::new(tokio::sync::Notify::new());
    for link in &links {
        link.set_waker(wake.clone());
    }
    tokio::spawn(async move {
        let mut s = Session {
            peer_node_id,
            links,
            wake: wake.clone(),
            mux: Mux::with_parity(odd),
            last_probe: HashMap::new(),
            cc: HashMap::new(),
            inflight: std::collections::BTreeMap::new(),
            outbox: std::collections::VecDeque::new(),
            retx_queue: std::collections::VecDeque::new(),
            retx_pending: std::collections::HashSet::new(),
            dup_acks: HashMap::new(),
            recover: HashMap::new(),
            last_ack: HashMap::new(),
            high_sack: HashMap::new(),
            pace_at: None,
            pings: HashMap::new(),
            misses: HashMap::new(),
            pending_reads: HashMap::new(),
            write_queue: HashMap::new(),
            pending_opens: HashMap::new(),
            awaiting_open: HashMap::new(),
            flushing: HashMap::new(),
            ended_streams: std::collections::VecDeque::new(),
            services: Vec::new(),
            local: hello.clone(),
            ctrl_unacked: std::collections::BTreeMap::new(),
            ctrl_seen: ReplayWindow::new(CONTROL_WINDOW),
            peer_hello_nonce: None,
            version: max_version,
            frame_seq: fresh_frame_seq(),
            ready: false,
            stopped: false,
            events,
            handle_services: shared_services,
            handle_name: peer_name_shared,
            handle_routes: routes,
            handle_version: version,
        };
        let sent = s.send_frame(
            kind::HELLO,
            bincode::serialize(&hello).unwrap_or_default(),
            false,
        );
        tracing::info!(
            "[overlay session] hello sent to {} ({sent})",
            s.peer_node_id
        );
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let pace_at = s.pace_at;
            tokio::select! {
                _ = async {
                    match pace_at {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending().await,
                    }
                } => s.flush(),
                cmd = cmd_rx.recv() => match cmd {
                    Some(SessionCommand::Shutdown) | None => break,
                    Some(c) => s.handle_command(c).await,
                },
                _ = ticker.tick() => s.tick().await,
                _ = wake.notified() => s.drain_inbound().await,
            }
            if s.stopped {
                break;
            }
        }
        for (_, (_, reply)) in s.awaiting_open.drain() {
            let _ = reply.try_send(Err(OverlayError::Closed(format!(
                "the session with {} ended",
                s.peer_node_id
            ))));
        }
        let _ = s.events.send(SessionEvent::Down {
            peer: s.peer_node_id.clone(),
            reason: "session ended".into(),
        });
    });
    handle
}

/// Where a session's frame numbers start: a random point below 2^40, counted up from there.
///
/// Random, so two processes that talk to the same peer rarely start on the same number. Below 2^40, so the
/// numbers stay exact in a JavaScript double (which holds integers up to 2^53): a receiver in any language
/// counts them correctly. A restarted peer is heard whatever its base, because it announces itself with a
/// new hello nonce (see `note_peer_hello`).
fn fresh_frame_seq() -> u64 {
    rand::random::<u64>() >> 24
}

fn random_nonce() -> [u8; 16] {
    let mut n = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut n);
    n
}

impl Session {
    fn next_seq(&mut self) -> u64 {
        self.frame_seq += 1;
        self.frame_seq
    }

    fn encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
        bincode::serialize(value).unwrap_or_default()
    }

    fn send_frame(&mut self, kind: u8, body: Vec<u8>, bulk: bool) -> bool {
        let seq = self.next_seq();
        // A reliable control frame goes out on every live route: a route that dies with it costs no receipt round trip.
        let mut flags = if bulk { protocol::flags::BULK } else { 0 };
        if protocol::is_reliable(kind) {
            flags |= protocol::flags::MIRROR;
        }
        let frame = Frame {
            version: self.version,
            kind,
            flags,
            seq,
            body,
        };
        let sent = self.dispatch(&frame);
        if protocol::is_reliable(kind) {
            // Kept until the peer's receipt comes back; a frame that could not go out at all is
            // tried again on the next resend, so it still counts as queued.
            let now = Instant::now();
            self.ctrl_unacked.insert(seq, (frame, now, now));
            return true;
        }
        sent
    }

    /// Resend the control frames whose receipt has not come back.
    fn resend_control(&mut self) {
        let now = Instant::now();
        let due: Vec<u64> = self
            .ctrl_unacked
            .iter()
            .filter(|(_, (_, _, last))| now.duration_since(*last) >= CTRL_RESEND)
            .map(|(seq, _)| *seq)
            .collect();
        for seq in due {
            let Some((frame, first, _)) = self.ctrl_unacked.get(&seq).cloned() else {
                continue;
            };
            if now.duration_since(first) > CTRL_GIVE_UP {
                tracing::warn!("[overlay session] {}: no receipt for a control frame in {CTRL_GIVE_UP:?}; closing", self.peer_node_id);
                self.stopped = true;
                return;
            }
            let sent = self.dispatch(&frame);
            tracing::trace!(
                "[overlay session] {}: control {:#04x} seq {seq} resent (sent {sent})",
                self.peer_node_id,
                frame.kind
            );
            if let Some(entry) = self.ctrl_unacked.get_mut(&seq) {
                entry.2 = now;
            }
        }
    }

    /// A hello with a nonce this session has not seen starts a new numbering.
    ///
    /// A peer that restarted counts its control frames from a fresh random base, which the window would
    /// refuse as older than what it has already seen, so the restarted peer would never be heard. Resent
    /// copies of a hello carry the same nonce, so they do not reset the window and stay duplicates.
    fn note_peer_hello(&mut self, frame: &Frame) {
        let Ok(hello) = frame.decode::<Hello>() else {
            return;
        };
        if self.peer_hello_nonce != Some(hello.nonce) {
            self.peer_hello_nonce = Some(hello.nonce);
            self.ctrl_seen = ReplayWindow::new(CONTROL_WINDOW);
        }
    }

    /// A control frame arrived: send its receipt, and say whether to act on it. False for a copy
    /// already acted on, and for one older than the window, which cannot be told from a copy.
    fn admit_control(&mut self, frame: &Frame) -> bool {
        let receipt = Self::encode(&CtrlAck { seq: frame.seq });
        self.send_frame(kind::CTRL_ACK, receipt, false);
        let first = self.ctrl_seen.accept(frame.seq);
        tracing::trace!(
            "[overlay session] {}: control {:#04x} seq {} {}",
            self.peer_node_id,
            frame.kind,
            frame.seq,
            if first { "arrived" } else { "arrived again" }
        );
        first
    }

    /// Put a frame on a live route, cheapest first, and on the next one when a route refuses it, so one congested route
    /// never holds a frame back while another is free. A mirrored frame goes out on every live route instead: the peer
    /// takes the first copy to arrive and ignores the rest.
    fn dispatch(&mut self, frame: &Frame) -> bool {
        let refs: Vec<&Arc<dyn Link>> = self.links.iter().collect();
        let ranked = crate::link::ranked_routes(&refs);
        let live: Vec<&Arc<dyn Link>> = ranked.iter().copied().filter(|l| l.is_up()).collect();
        // With no live route, the cheapest route that is not closed still gets the frame, as `best_route` does.
        let candidates: Vec<&Arc<dyn Link>> = if live.is_empty() {
            ranked.iter().copied().take(1).collect()
        } else {
            live
        };
        if frame.is_mirrored() {
            let mut any = false;
            for link in &candidates {
                any |= link.send(frame).is_ok();
            }
            return any;
        }
        candidates.iter().any(|link| link.send(frame).is_ok())
    }

    /// The route a bulk frame should go out on: striped, weighted by measured throughput.
    ///
    /// The route with the least (used share − bandwidth share) skew wins, which spreads bulk
    /// traffic across every healthy path instead of hammering the fastest one.
    fn route_for_bulk(&mut self, allowed: &[u32]) -> Option<usize> {
        let live: Vec<Arc<dyn Link>> = self
            .links
            .iter()
            .filter(|l| allowed.contains(&l.id()))
            .cloned()
            .collect();
        if live.is_empty() {
            return None;
        }
        let total: f64 = live
            .iter()
            .map(|l| (l.stats().metrics().mbps * 1_000.0).max(1.0))
            .sum();
        let mut best: Option<(usize, f64)> = None;
        for (i, link) in live.iter().enumerate() {
            let m = link.stats().metrics();
            let share = (m.mbps * 1_000.0).max(1.0) / total;
            let sent = link.stats().frames_sent().max(1) as f64;
            let used = m.active as f64 / sent;
            let skew = used - share;
            if best.map(|(_, b)| skew < b).unwrap_or(true) {
                best = Some((i, skew));
            }
        }
        let index = best.map(|(i, _)| i)?;
        self.links.iter().position(|l| Arc::ptr_eq(l, &live[index]))
    }

    fn data_frame(&mut self, f: &OutFrame, mirrored: bool) -> Frame {
        let body = Self::encode(&Data {
            stream: f.stream.0,
            seq: f.seq,
            fin: f.fin,
            payload: f.payload.clone(),
        });
        let seq = self.next_seq();
        let mut flags = 0;
        if f.payload.len() >= BULK_THRESHOLD {
            flags |= protocol::flags::BULK;
        }
        if mirrored {
            flags |= protocol::flags::MIRROR;
        }
        Frame {
            version: self.version,
            kind: kind::DATA,
            flags,
            seq,
            body,
        }
    }

    fn routes(&self) -> Vec<RouteReport> {
        self.links
            .iter()
            .map(|l| {
                let m = l.stats().metrics();
                let cc = self.cc.get(&l.id()).cloned().unwrap_or_default();
                RouteReport {
                    kind: l.kind().as_str().to_string(),
                    rtt_ms: round3(m.rtt_ms),
                    loss: round3(m.loss),
                    mbps: round3(m.mbps),
                    active: m.up,
                    cwnd: cc.cwnd(),
                    in_flight: cc.in_flight(),
                    srtt_ms: round3(cc.srtt().map_or(0.0, |d| d.as_secs_f64() * 1000.0)),
                    rto_ms: round3(cc.rto().as_secs_f64() * 1000.0),
                    sent_bytes: cc.sent_bytes(),
                    retx_bytes: cc.retx_bytes(),
                }
            })
            .collect()
    }

    async fn handle_command(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::Shutdown => self.stopped = true,
            SessionCommand::Punch { msg } => {
                self.send_frame(kind::CANDIDATE, Self::encode(&msg), false);
            }
            SessionCommand::Advertise { services } => {
                self.local.services = services;
                let hello = Self::encode(&self.local);
                self.send_frame(kind::HELLO, hello, false);
            }
            SessionCommand::AddLink { link } => {
                if !self.links.iter().any(|l| l.id() == link.id()) {
                    link.set_waker(self.wake.clone());
                    let up = link.is_up();
                    let kind = link.kind();
                    let peer = self.peer_node_id.clone();
                    self.links.push(link);
                    let _ = self
                        .events
                        .send(SessionEvent::RouteChanged { peer, kind, up });
                }
            }
            SessionCommand::Open { service, reply } => {
                let stream = self.mux.open(service.clone());
                let body = Self::encode(&Open {
                    stream: stream.0,
                    service: service.clone(),
                    node_id: self.local.node_id.clone(),
                });
                tracing::debug!(
                    "[overlay session] {}: open stream {} for {service}",
                    self.peer_node_id,
                    stream.0
                );
                if self.send_frame(kind::OPEN, body, false) {
                    // Answered by the peer's OPEN_OK or OPEN_ERR.
                    self.awaiting_open.insert(stream.0, (service, reply));
                } else {
                    self.mux.remove_send(stream);
                    self.mux.remove_recv(stream);
                    let _ = reply.try_send(Err(OverlayError::Unreachable {
                        node: self.peer_node_id.clone(),
                    }));
                }
            }
            SessionCommand::Send { stream, bytes, fin } => {
                let queue = self.write_queue.entry(stream.0).or_default();
                if !bytes.is_empty() {
                    queue.chunks.push_back(bytes);
                }
                if fin && !queue.fin {
                    // The end of the stream travels as its own empty frame, after every byte before it.
                    queue.fin = true;
                    queue.chunks.push_back(Vec::new());
                }
                self.pump(stream);
            }
            SessionCommand::Recv { stream, reply } => {
                if let Some(bytes) = self.mux.recv_side(stream).and_then(|r| r.take()) {
                    let granted = self
                        .mux
                        .recv_side(stream)
                        .map(|r| r.window_update())
                        .unwrap_or(0);
                    let _ = reply.try_send(Ok(Some(bytes)));
                    self.grant_window(stream, granted);
                    return;
                }
                match self.end_of(stream) {
                    // Nothing buffered, and the stream has ended: its end, or the error it ended with.
                    Some(outcome) => {
                        let _ = reply.try_send(outcome);
                    }
                    None => {
                        self.pending_reads.insert(stream.0, PendingRead(reply));
                    }
                }
            }
            SessionCommand::Authorize {
                stream,
                service,
                ok,
                reason,
            } => {
                tracing::debug!(
                    "[overlay session] {}: stream {} for {service}: {}",
                    self.peer_node_id,
                    stream.0,
                    if ok { "accepted" } else { reason.as_str() }
                );
                if self.pending_opens.remove(&stream.0).is_none() {
                    // The peer closed it before we decided: nothing to accept or refuse.
                    tracing::debug!(
                        "[overlay session] {}: no open pending for stream {}",
                        self.peer_node_id,
                        stream.0
                    );
                    return;
                }
                if ok {
                    self.mux.accept(stream, service);
                    let body = Self::encode(&OpenOk {
                        stream: stream.0,
                        route: self.best_route_name(),
                    });
                    self.send_frame(kind::OPEN_OK, body, false);
                } else {
                    // The code tells the opener which refusal this was; the reason says it in words.
                    let code = match reason.as_str() {
                        "no such service" => "no_such_service",
                        r if r.contains("a minute") => "rate_limited",
                        _ => "denied",
                    };
                    let body = Self::encode(&OpenErr {
                        stream: stream.0,
                        code: code.into(),
                        reason,
                    });
                    self.send_frame(kind::OPEN_ERR, body, false);
                }
            }
            SessionCommand::Flush { stream, reply } => {
                if self.stream_flushed(stream) {
                    let _ = reply.try_send(true);
                    return;
                }
                // The end goes out after the bytes already queued, as an empty FIN frame, unless it went out already.
                let fin_sent = self
                    .mux
                    .send_side(stream)
                    .is_some_and(|send| send.fin_sent());
                if !fin_sent {
                    let queue = self.write_queue.entry(stream.0).or_default();
                    if !queue.fin {
                        queue.fin = true;
                        queue.chunks.push_back(Vec::new());
                    }
                }
                self.flushing.entry(stream.0).or_default().push(reply);
                self.pump(stream);
            }
            SessionCommand::Close {
                stream,
                code,
                reason,
            } => {
                tracing::debug!(
                    "[overlay session] {}: closing stream {} ({code})",
                    self.peer_node_id,
                    stream.0
                );
                let body = Self::encode(&Close {
                    stream: stream.0,
                    code: code.clone(),
                    reason: reason.clone(),
                });
                self.send_frame(kind::CLOSE, body, false);
                self.mux.remove_send(stream);
                self.mux.remove_recv(stream);
                self.forget_stream(stream.0);
                // A flush still waiting on this stream gets no answer: it was not flushed.
                self.flushing.remove(&stream.0);
                if code == "closed" {
                    self.note_ended(stream.0);
                }
                // A read waiting on the stream gets the end if it closed cleanly, otherwise the error.
                if let Some(PendingRead(reply)) = self.pending_reads.remove(&stream.0) {
                    let outcome = if code == "closed" {
                        Ok(None)
                    } else {
                        Err(stream_error(
                            &self.peer_node_id,
                            stream.0,
                            format!("we closed it with code {code}: {reason}"),
                        ))
                    };
                    let _ = reply.try_send(outcome);
                }
            }
        }
    }

    fn grant_window(&mut self, stream: StreamId, credit: u64) {
        if credit > 0 {
            let body = Self::encode(&Window {
                stream: stream.0,
                credit,
            });
            self.send_frame(kind::WINDOW, body, false);
        }
    }

    /// Frame whatever the stream's window allows and send what the routes have room for.
    /// Anything left waits: for credit from the peer, or for room on a route.
    fn pump(&mut self, stream: StreamId) {
        self.frame_pending(stream);
        self.flush();
    }

    /// Move the stream's queued writes into frames, as far as its window allows. The rest stays
    /// queued and goes back to the front: dropping it would lose bytes from the middle.
    fn frame_pending(&mut self, stream: StreamId) {
        loop {
            let chunk = match self.write_queue.get_mut(&stream.0) {
                Some(q) => q.chunks.pop_front(),
                None => return,
            };
            let Some(chunk) = chunk else { return };
            let last = self
                .write_queue
                .get(&stream.0)
                .map(|q| q.fin && q.chunks.is_empty())
                .unwrap_or(false);
            let frames = match self.mux.send_side(stream) {
                Some(s) => s.frame(&chunk, last),
                None => return,
            };
            let taken: usize = frames.iter().map(|f| f.payload.len()).sum();
            if taken < chunk.len() {
                if let Some(q) = self.write_queue.get_mut(&stream.0) {
                    q.chunks.push_front(chunk[taken..].to_vec());
                }
            }
            if frames.is_empty() {
                return;
            }
            let window_closed = taken < chunk.len();
            self.outbox.extend(frames);
            if window_closed {
                return; // the rest waits for a WINDOW from the peer
            }
            let done = self
                .write_queue
                .get(&stream.0)
                .map(|q| q.chunks.is_empty())
                .unwrap_or(true);
            if done {
                self.write_queue.remove(&stream.0);
                return;
            }
        }
    }

    /// The routes a frame may use: the live ones, or with none live the best that is not closed.
    fn usable_links(&self) -> Vec<Arc<dyn Link>> {
        let live: Vec<Arc<dyn Link>> = self.links.iter().filter(|l| l.is_up()).cloned().collect();
        if !live.is_empty() {
            return live;
        }
        let refs: Vec<&Arc<dyn Link>> = self.links.iter().collect();
        crate::link::best_route(&refs)
            .map(|l| vec![l.clone()])
            .unwrap_or_default()
    }

    /// The route a frame of `cost` bytes goes out on now, or `Err` with the time pacing allows it
    /// (`None`: it waits for an acknowledgement, or for a route).
    /// The routes a frame of `cost` bytes may go out on now, best first: the striped choice for bulk, then every other
    /// open route cheapest first. `Err` carries the time pacing allows (`None`: it waits for an acknowledgement, or for
    /// a route).
    fn pick_route(
        &mut self,
        bulk: bool,
        cost: u64,
        avoid: Option<u32>,
        retx: bool,
        now: Instant,
    ) -> std::result::Result<Vec<Arc<dyn Link>>, Option<Instant>> {
        let usable = self.usable_links();
        let mut open: Vec<Arc<dyn Link>> = Vec::new();
        let mut wake: Option<Instant> = None;
        for link in &usable {
            // A resend prefers another route than the one that lost the frame, when there is one.
            if avoid == Some(link.id()) && usable.len() > 1 {
                continue;
            }
            let cc = self.cc.entry(link.id()).or_default();
            // A resend ignores the window (only pacing holds it back): the frames behind the
            // lost one are delivered but cannot be acknowledged until it arrives, so they keep
            // the window full and waiting for room would wait for the very resend that frees it.
            if !retx && !cc.has_room(cost) {
                continue;
            }
            match cc.pace_wait(now) {
                None => open.push(link.clone()),
                Some(at) => wake = Some(wake.map_or(at, |w| w.min(at))),
            }
        }
        if open.is_empty() {
            return Err(wake);
        }
        let mut ordered: Vec<Arc<dyn Link>> = Vec::with_capacity(open.len());
        if bulk {
            let ids: Vec<u32> = open.iter().map(|l| l.id()).collect();
            if let Some(i) = self.route_for_bulk(&ids) {
                ordered.push(self.links[i].clone());
            }
        }
        let refs: Vec<&Arc<dyn Link>> = open.iter().collect();
        for link in crate::link::ranked_routes(&refs) {
            if !ordered.iter().any(|o| o.id() == link.id()) {
                ordered.push(link.clone());
            }
        }
        Ok(ordered)
    }

    /// Send what the routes have room for: resends first, then new data. What does not fit waits;
    /// an acknowledgement, a tick or the pacing clock brings it back here.
    fn flush(&mut self) {
        let now = Instant::now();
        self.pace_at = None;
        loop {
            let (frame, avoid, retx) = if let Some((f, route)) = self.retx_queue.front() {
                if !self.retx_pending.contains(&(f.stream.0, f.seq)) {
                    self.retx_queue.pop_front(); // acknowledged while it waited
                    continue;
                }
                (f.clone(), Some(*route), true)
            } else if let Some(f) = self.outbox.front() {
                (f.clone(), None, false)
            } else {
                return;
            };
            if self.mux.send_side(frame.stream).is_none() {
                // The stream closed while its frame waited.
                if retx {
                    self.retx_queue.pop_front();
                    self.retx_pending.remove(&(frame.stream.0, frame.seq));
                } else {
                    self.outbox.pop_front();
                }
                continue;
            }
            let cost = cc::cost(frame.payload.len());
            let bulk = frame.payload.len() >= BULK_THRESHOLD;
            let candidates = match self.pick_route(bulk, cost, avoid, retx, now) {
                Ok(candidates) => candidates,
                Err(wake) => {
                    self.pace_at = wake;
                    return;
                }
            };
            let wire = self.data_frame(&frame, false);
            // The first route that takes the frame carries it. When every route's queue is full, the next tick tries again.
            let Some(link) = candidates.into_iter().find(|link| link.send(&wire).is_ok()) else {
                return;
            };
            link.stats().record_data_out(cost);
            tracing::trace!(
                "[overlay session] {}: send stream {} seq {} on {} (retx {retx})",
                self.peer_node_id,
                frame.stream.0,
                frame.seq,
                link.kind().as_str()
            );
            if retx {
                self.retx_queue.pop_front();
                self.retx_pending.remove(&(frame.stream.0, frame.seq));
            } else {
                self.outbox.pop_front();
            }
            let route = link.id();
            self.cc
                .entry(route)
                .or_default()
                .on_sent(cost, frame.payload.len(), retx, now);
            self.inflight.insert(
                (frame.stream.0, frame.seq),
                InFlight {
                    route,
                    cost,
                    sent_at: now,
                    retx,
                },
            );
        }
    }

    /// A data frame left the books of `route` (acknowledged, lost or dropped with its stream).
    fn left_route(&self, route: u32, wire_bytes: u64) {
        if let Some(link) = self.links.iter().find(|l| l.id() == route) {
            link.stats().record_acked(wire_bytes);
        }
    }

    /// A frame is given up on: off the route's books, and queued to go out again.
    fn mark_lost(&mut self, key: (u64, u64), now: Instant, why: &str) -> bool {
        tracing::debug!(
            "[overlay session] {}: stream {} seq {} lost ({why})",
            self.peer_node_id,
            key.0,
            key.1
        );
        let Some(entry) = self.inflight.remove(&key) else {
            return false;
        };
        self.left_route(entry.route, entry.cost);
        let newest = self
            .inflight
            .range((key.0, 0)..=(key.0, u64::MAX))
            .next_back()
            .map_or(key.1, |(k, _)| k.1);
        let recover = self.recover.entry(key.0).or_default();
        *recover = (*recover).max(newest + 1);
        self.cc
            .entry(entry.route)
            .or_default()
            .on_lost(entry.cost, entry.sent_at, now);
        let frame = self
            .mux
            .send_side(StreamId(key.0))
            .and_then(|s| s.unacked_frame(key.1).cloned());
        if let Some(frame) = frame {
            if self.retx_pending.insert(key) {
                self.retx_queue.push_back((frame, entry.route));
            }
        }
        true
    }

    /// Whether the frame at `key` has been out for longer than its route's smoothed round trip.
    fn older_than_round_trip(&self, key: (u64, u64), now: Instant) -> bool {
        self.inflight.get(&key).is_some_and(|e| {
            let srtt = self.cc.get(&e.route).and_then(RouteCc::srtt);
            now.duration_since(e.sent_at) > srtt.unwrap_or_default()
        })
    }

    /// Frames that outlived their route's timeout are lost: the route's window shrinks, its
    /// timeout doubles, and the frames go out again, on another route where there is one.
    fn expire(&mut self) {
        let now = Instant::now();
        let mut due: Vec<(u64, u64)> = Vec::new();
        let mut routes: Vec<u32> = Vec::new();
        let mut head: Option<u64> = None;
        for (key, entry) in &self.inflight {
            let is_head = head != Some(key.0);
            head = Some(key.0);
            let rto = self
                .cc
                .get(&entry.route)
                .map_or(cc::INITIAL_RTO, RouteCc::rto);
            // Behind the oldest unacknowledged frame, a frame is only waiting for the cumulative
            // acknowledgement to get past the gap in front of it, as long as the peer keeps
            // answering: it is not lost, and sending it again would only add load to a path that
            // just dropped something. With no answer since it went out, it counts as lost.
            let heard = self
                .last_ack
                .get(&key.0)
                .is_some_and(|t| *t > entry.sent_at && now.duration_since(*t) < rto);
            if now.duration_since(entry.sent_at) >= rto && (is_head || !heard) {
                due.push(*key);
                if !routes.contains(&entry.route) {
                    routes.push(entry.route);
                }
            }
        }
        for key in due {
            tracing::trace!(
                "[overlay session] {}: stream {} seq {} timed out",
                self.peer_node_id,
                key.0,
                key.1
            );
            self.mark_lost(key, now, "timeout");
        }
        for route in routes {
            if let Some(cc) = self.cc.get_mut(&route) {
                cc.back_off();
            }
        }
    }

    /// A stream is gone: nothing of it stays on the books.
    fn forget_stream(&mut self, stream: u64) {
        let keys: Vec<(u64, u64)> = self
            .inflight
            .range((stream, 0)..=(stream, u64::MAX))
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            if let Some(entry) = self.inflight.remove(&key) {
                if let Some(cc) = self.cc.get_mut(&entry.route) {
                    cc.release(entry.cost);
                }
                self.left_route(entry.route, entry.cost);
            }
        }
        self.outbox.retain(|f| f.stream.0 != stream);
        self.retx_queue.retain(|(f, _)| f.stream.0 != stream);
        self.retx_pending.retain(|(s, _)| *s != stream);
        self.dup_acks.remove(&stream);
        self.recover.remove(&stream);
        self.last_ack.remove(&stream);
        self.high_sack.remove(&stream);
    }

    /// An acknowledgement: everything below `next` on the stream has arrived, and so have the
    /// frames in the `sack` ranges.
    fn on_ack(&mut self, stream: u64, next: u64, sack: &[(u64, u64)]) {
        let now = Instant::now();
        self.last_ack.insert(stream, now);
        let mut keys: Vec<(u64, u64)> = self
            .inflight
            .range((stream, 0)..(stream, next))
            .map(|(k, _)| *k)
            .collect();
        let cumulative = keys.len();
        let mut high: Option<u64> = None;
        for &(from, to) in sack {
            // A range is the peer's word: bound what it can make us walk.
            let to = to.min(from.saturating_add(MAX_SACK_SPAN));
            if from < next || from >= to {
                continue;
            }
            keys.extend(
                self.inflight
                    .range((stream, from)..(stream, to))
                    .map(|(k, _)| *k),
            );
            high = Some(high.map_or(to - 1, |h| h.max(to - 1)));
        }
        // A round trip is measured from the newest frame this acknowledgement covers, and only
        // when none of them was resent (the acknowledgement could be for either copy).
        let mut sample: Option<(u32, Duration)> = None;
        let mut resent = false;
        for key in &keys {
            let Some(entry) = self.inflight.remove(key) else {
                continue;
            };
            self.left_route(entry.route, entry.cost);
            resent |= entry.retx;
            sample = Some((entry.route, now.duration_since(entry.sent_at)));
            let cc = self.cc.entry(entry.route).or_default();
            // Held back by this window? Then the window may grow.
            let limited = cc.in_flight() + cc::MSS >= cc.cwnd();
            cc.on_acked(entry.cost, limited);
        }
        if let (Some((route, rtt)), false) = (sample, resent) {
            self.cc.entry(route).or_default().on_rtt(rtt);
        }
        self.retx_pending
            .retain(|(s, q)| *s != stream || *q >= next);
        if let Some(h) = high {
            let top = self.high_sack.entry(stream).or_default();
            *top = (*top).max(h);
        }
        if self.high_sack.get(&stream).is_some_and(|h| *h < next) {
            self.high_sack.remove(&stream);
        }
        if self.recover.get(&stream).is_some_and(|r| next >= *r) {
            self.recover.remove(&stream);
        } else if cumulative > 0 && self.recover.contains_key(&stream) {
            // A partial acknowledgement: what it stops at was lost along with the frame just repaired.
            // That needs a later frame to have arrived: with nothing above the gap, the frame in it
            // may only be on its way, and an acknowledgement is a snapshot of what had arrived.
            let key = (stream, next);
            let original = self.inflight.get(&key).is_some_and(|e| !e.retx);
            let overtaken = self.high_sack.get(&stream).is_some_and(|h| *h > next);
            if original && overtaken && self.older_than_round_trip(key, now) {
                self.mark_lost(key, now, "partial");
            }
        }
        // Frames below the highest one the peer has, that are older than a round trip and a
        // quarter by now: they went out first and did not arrive, which on one path means lost.
        // The wait is the slowest route's, so a frame merely overtaken by one that took a faster
        // route is left alone; a resend, which may still be on its way, waits twice as long.
        if let Some(top) = self.high_sack.get(&stream).copied() {
            let slowest = self
                .cc
                .values()
                .filter_map(RouteCc::srtt)
                .max()
                .unwrap_or_default();
            let behind: Vec<(u64, u64)> = self
                .inflight
                .range((stream, 0)..(stream, top))
                .filter(|(_, e)| {
                    let wait = slowest + slowest / 4;
                    now.duration_since(e.sent_at) > if e.retx { wait * 2 } else { wait }
                })
                .map(|(k, _)| *k)
                .collect();
            for key in behind {
                self.mark_lost(key, now, "sack");
            }
        }
        // The same acknowledgement again and again means a frame after the gap keeps arriving
        // while `next` does not: it was lost, and waiting for its timeout would waste a round trip.
        // (A peer that reports ranges is covered above.)
        let entry = self.dup_acks.entry(stream).or_insert((next, 0));
        if entry.0 != next || cumulative > 0 {
            *entry = (next, 0);
        } else {
            entry.1 += 1;
            if entry.1 == DUP_ACKS {
                let key = (stream, next);
                if self.older_than_round_trip(key, now) {
                    self.mark_lost(key, now, "dupack");
                }
            }
        }
        self.flush();
    }

    async fn tick(&mut self) {
        self.drain_inbound().await;
        self.answer_flushes();
        self.probe();
        self.resend_control();
        // Republish the measurements so `overlay.peers` and group placement see current numbers.
        *self.handle_routes.write() = self.routes();
        if self.ready {
            self.expire();
        }
        self.flush();
    }

    async fn drain_inbound(&mut self) {
        let links = self.links.clone();
        for link in links {
            // Bounded per pass so one busy route cannot starve the others; a route that had more
            // wakes the session again for another pass.
            for taken in 0..=64 {
                if taken == 64 {
                    self.wake.notify_one();
                    break;
                }
                match link.try_recv() {
                    // A ping is answered on the route it came in on, so the answer measures that
                    // route and not whichever one is best right now.
                    Some(frame) if frame.kind == kind::PING => self.answer_ping(&frame, &link),
                    Some(frame) if protocol::is_reliable(frame.kind) => {
                        if frame.kind == kind::HELLO {
                            self.note_peer_hello(&frame);
                        }
                        if self.admit_control(&frame) {
                            self.on_frame(&frame);
                        }
                    }
                    Some(frame) => self.on_frame(&frame),
                    None => break,
                }
            }
            if !link.is_up() {
                link.mark_down();
            }
        }
        // Hand over anything a pending read was waiting for.
        let waiting: Vec<u64> = self.pending_reads.keys().copied().collect();
        for id in waiting {
            let Some(recv) = self.mux.recv_side(StreamId(id)) else {
                continue;
            };
            let Some(bytes) = recv.take() else { continue };
            let granted = recv.window_update();
            if let Some(PendingRead(reply)) = self.pending_reads.remove(&id) {
                let _ = reply.try_send(Ok(Some(bytes)));
            }
            self.grant_window(StreamId(id), granted);
        }
    }

    /// The session is up: record what the peer told us and tell the node.
    fn become_ready(&mut self, version: u16, name: String, services: Vec<protocol::ServiceInfo>) {
        self.version = version as u8;
        self.services = services.clone();
        *self.handle_services.write() = services.clone();
        *self.handle_name.write() = name;
        *self.handle_version.write() = version;
        *self.handle_routes.write() = self.routes();
        if self.ready {
            return;
        }
        tracing::info!(
            "[overlay session] {} is up: protocol v{version}",
            self.peer_node_id
        );
        self.ready = true;
        let peer = self.peer_node_id.clone();
        let _ = self.events.send(SessionEvent::Ready {
            peer,
            version,
            services,
        });
        // Tell the peer what we can do, so it can place streams too.
        let routes = Self::encode(&Routes {
            routes: self.routes(),
        });
        self.send_frame(kind::ROUTES, routes, false);
    }

    fn on_frame(&mut self, frame: &Frame) {
        match frame.kind {
            kind::HELLO => {
                let Ok(hello) = frame.decode::<Hello>() else {
                    return;
                };
                if hello.node_id == self.peer_node_id {
                    let _ = self.events.send(SessionEvent::Hello {
                        peer: self.peer_node_id.clone(),
                        name: hello.name.clone(),
                        ext: hello.ext.clone(),
                    });
                }
                // The handshake already proved who is on the other end; a hello claiming to be
                // someone else is refused rather than believed.
                let agreed = if hello.node_id != self.peer_node_id {
                    Err(format!(
                        "the hello names {} but the handshake proved {}",
                        hello.node_id, self.peer_node_id
                    ))
                } else {
                    protocol::negotiate(
                        hello.min_version,
                        hello.max_version,
                        self.local.min_version,
                        self.local.max_version,
                    )
                    .ok_or_else(|| {
                        format!(
                            "no common protocol version: it speaks {}, we speak {}-{}",
                            hello.range(),
                            self.local.min_version,
                            self.local.max_version
                        )
                    })
                };
                let ack = HelloAck {
                    version: *agreed.as_ref().unwrap_or(&0),
                    node_id: self.local.node_id.clone(),
                    name: self.local.name.clone(),
                    services: self.local.services.clone(),
                    nonce: hello.nonce,
                    reason: agreed.as_ref().err().cloned().unwrap_or_default(),
                    ext: Vec::new(),
                };
                self.send_frame(kind::HELLO_ACK, Self::encode(&ack), false);
                match agreed {
                    Ok(version) => self.become_ready(version, hello.name, hello.services),
                    Err(reason) => {
                        tracing::warn!("[overlay session] refused {}: {reason}", self.peer_node_id);
                        self.stopped = true;
                        let _ = self.events.send(SessionEvent::Refused {
                            peer: self.peer_node_id.clone(),
                            reason,
                        });
                    }
                }
            }
            kind::HELLO_ACK => {
                let Ok(ack) = frame.decode::<HelloAck>() else {
                    return;
                };
                if ack.nonce != self.local.nonce {
                    tracing::debug!(
                        "[overlay session] a hello answer from {} for another hello",
                        self.peer_node_id
                    );
                    return;
                }
                if ack.version == 0 {
                    tracing::warn!(
                        "[overlay session] {} refused us: {}",
                        self.peer_node_id,
                        ack.reason
                    );
                    self.stopped = true;
                    let _ = self.events.send(SessionEvent::Refused {
                        peer: self.peer_node_id.clone(),
                        reason: ack.reason.clone(),
                    });
                    return;
                }
                self.become_ready(ack.version, ack.name, ack.services);
            }
            kind::OPEN => {
                let Ok(open) = frame.decode::<Open>() else {
                    return;
                };
                if !self.mux.is_peer_stream(StreamId(open.stream))
                    || self.pending_opens.contains_key(&open.stream)
                {
                    let body = Self::encode(&OpenErr {
                        stream: open.stream,
                        code: "protocol".into(),
                        reason: "that stream id is not yours to open".into(),
                    });
                    self.send_frame(kind::OPEN_ERR, body, false);
                    return;
                }
                // Ask the node first: the ACL lives there, and a refused peer must never reach
                // a local socket.
                let peer = self.peer_node_id.clone();
                let _ = self.events.send(SessionEvent::OpenRequest {
                    peer,
                    stream: StreamId(open.stream),
                    service: open.service.clone(),
                });
                self.pending_opens.insert(open.stream, open.service);
            }
            kind::OPEN_OK => {
                let Ok(ok) = frame.decode::<OpenOk>() else {
                    return;
                };
                tracing::debug!(
                    "[overlay session] {}: stream {} accepted by the peer",
                    self.peer_node_id,
                    ok.stream
                );
                if let Some((_, reply)) = self.awaiting_open.remove(&ok.stream) {
                    let _ = reply.try_send(Ok(StreamId(ok.stream)));
                }
            }
            kind::OPEN_ERR => {
                let Ok(err) = frame.decode::<OpenErr>() else {
                    return;
                };
                tracing::debug!(
                    "[overlay session] {}: the peer refused stream {}: {}",
                    self.peer_node_id,
                    err.stream,
                    err.reason
                );
                if let Some((service, reply)) = self.awaiting_open.remove(&err.stream) {
                    let refusal = match err.code.as_str() {
                        "no_such_service" => OverlayError::NoSuchService { service },
                        "rate_limited" => OverlayError::RateLimited {
                            service,
                            reason: err.reason.clone(),
                        },
                        "denied" => OverlayError::Denied {
                            node: self.local.node_id.clone(),
                            service,
                        },
                        _ => OverlayError::Closed(format!(
                            "{} refused the stream: {}",
                            self.peer_node_id, err.reason
                        )),
                    };
                    let _ = reply.try_send(Err(refusal));
                }
                self.mux.remove_send(StreamId(err.stream));
                self.mux.remove_recv(StreamId(err.stream));
                self.forget_stream(err.stream);
                self.flushing.remove(&err.stream);
                if let Some(PendingRead(reply)) = self.pending_reads.remove(&err.stream) {
                    let _ = reply.try_send(Err(stream_error(
                        &self.peer_node_id,
                        err.stream,
                        format!("the peer refused it: {}", err.reason),
                    )));
                }
            }
            kind::DATA => {
                let Ok(data) = frame.decode::<Data>() else {
                    return;
                };
                let fin = data.fin;
                let stream = data.stream;
                let seq = data.seq;
                tracing::trace!(
                    "[overlay session] {}: data stream {stream} seq {seq} fin {fin}",
                    self.peer_node_id
                );
                let out = OutFrame {
                    stream: StreamId(stream),
                    seq,
                    payload: data.payload,
                    fin,
                };
                let delivered = match self.mux.recv_side(StreamId(stream)) {
                    Some(recv) => !recv.accept(out).is_empty(),
                    // Not a stream we have (yet): no acknowledgement, so the sender sends it again
                    // rather than believing it arrived.
                    None => {
                        tracing::debug!(
                            "[overlay session] {}: data for unknown stream {stream}",
                            self.peer_node_id
                        );
                        return;
                    }
                };
                // The end of the stream is taken in order by `accept`: closing here on a FIN that
                // overtook earlier frames would throw those frames away.
                // Cumulative, and sent for a duplicate too: a lost acknowledgement is repaired by
                // the resend it causes.
                let next = self
                    .mux
                    .recv_side(StreamId(stream))
                    .map(|r| r.next_expected())
                    .unwrap_or(0);
                let sack = self
                    .mux
                    .recv_side(StreamId(stream))
                    .map(|r| r.sack_ranges(SACK_RANGES))
                    .unwrap_or_default();
                let ack = Self::encode(&Ack {
                    stream,
                    seq: next,
                    sack,
                });
                self.send_frame(kind::ACK, ack, false);
                if delivered {
                    self.wake_reader(stream);
                }
                if fin {
                    self.end_reader(stream);
                }
            }
            kind::ACK => {
                let Some(ack) = Ack::parse(frame) else {
                    return;
                };
                if let Some(send) = self.mux.send_side(StreamId(ack.stream)) {
                    send.ack_below(ack.seq);
                }
                self.on_ack(ack.stream, ack.seq, &ack.sack);
                self.answer_flushes();
            }
            kind::WINDOW => {
                let Ok(w) = frame.decode::<Window>() else {
                    return;
                };
                if let Some(send) = self.mux.send_side(StreamId(w.stream)) {
                    send.grant(w.credit);
                }
                // Credit arrived: whatever was waiting behind the window goes now.
                self.pump(StreamId(w.stream));
            }
            kind::CLOSE => {
                let Ok(c) = frame.decode::<Close>() else {
                    return;
                };
                tracing::debug!(
                    "[overlay session] {}: the peer closed stream {} ({})",
                    self.peer_node_id,
                    c.stream,
                    c.code
                );
                self.pending_opens.remove(&c.stream);
                self.mux.remove_send(StreamId(c.stream));
                self.forget_stream(c.stream);
                self.flushing.remove(&c.stream);
                match self.mux.recv_side(StreamId(c.stream)) {
                    // A clean close with every frame in hand is the end. Anything else is an error for the reader,
                    // after the bytes that did arrive.
                    Some(recv) if c.code == "closed" && !recv.has_gap() => recv.close(),
                    Some(recv) => {
                        let why = if c.code == "closed" {
                            "the peer closed it with frames still missing".to_string()
                        } else {
                            format!("the peer closed it with code {}: {}", c.code, c.reason)
                        };
                        recv.abort(why);
                    }
                    None if c.code == "closed" => self.note_ended(c.stream),
                    None => {}
                }
                self.end_reader(c.stream);
            }
            kind::PONG => {
                let Ok(pong) = frame.decode::<Pong>() else {
                    return;
                };
                let Some((route, sent)) = self.pings.remove(&pong.nonce) else {
                    return;
                };
                let rtt = sent.elapsed().as_secs_f64() * 1000.0;
                if let Some(link) = self.links.iter().find(|l| l.id() == route) {
                    link.stats().probe_ok(rtt);
                }
                self.cc
                    .entry(route)
                    .or_default()
                    .on_rtt(Duration::from_secs_f64(rtt / 1000.0));
                self.misses.remove(&route);
            }
            kind::ROUTES => {
                // The peer's routes are informational: our own measurements decide where our
                // frames go, so a peer cannot talk us onto a worse path.
                let _ = frame.decode::<Routes>();
            }
            kind::CTRL_ACK => {
                if let Ok(receipt) = frame.decode::<CtrlAck>() {
                    self.ctrl_unacked.remove(&receipt.seq);
                }
            }
            kind::CANDIDATE => {
                // A build that agreed on less than the punch version never acts on one.
                if (self.version as u16) < protocol::VERSION_PUNCH {
                    return;
                }
                if let Ok(msg) = frame.decode::<PunchMsg>() {
                    let _ = self.events.send(SessionEvent::Punch {
                        peer: self.peer_node_id.clone(),
                        msg,
                    });
                }
            }
            kind::BYE => self.stopped = true,
            _ => {}
        }
    }

    fn answer_ping(&mut self, frame: &Frame, link: &Arc<dyn Link>) {
        let Ok(ping) = frame.decode::<Ping>() else {
            return;
        };
        let body = Self::encode(&Pong {
            nonce: ping.nonce,
            sent_us: ping.sent_us,
        });
        let seq = self.next_seq();
        let pong = Frame {
            version: self.version,
            kind: kind::PONG,
            flags: 0,
            seq,
            body,
        };
        if link.send(&pong).is_err() {
            // The route cannot take even a pong: answer on the best one rather than not at all.
            self.dispatch(&pong);
        }
    }

    /// What a read on the stream gets when nothing is buffered for it: `Some` once the stream has ended, with its end
    /// or the error it ended with; `None` while more bytes may still come. A stream this session has no record of is
    /// an error, unless it was closed cleanly here.
    fn end_of(&mut self, stream: StreamId) -> Option<Result<Option<Vec<u8>>>> {
        let aborted = match self.mux.recv_side(stream) {
            Some(recv) if recv.finished() && recv.buffered() == 0 => {
                recv.aborted().map(str::to_string)
            }
            Some(_) => return None,
            None if self.ended_streams.contains(&stream.0) => return Some(Ok(None)),
            None => {
                return Some(Err(stream_error(
                    &self.peer_node_id,
                    stream.0,
                    "it is not open",
                )))
            }
        };
        Some(match aborted {
            Some(why) => Err(stream_error(&self.peer_node_id, stream.0, why)),
            None => Ok(None),
        })
    }

    /// Remember a stream closed cleanly here, so a read on it later is the end and not an error.
    fn note_ended(&mut self, stream: u64) {
        if self.ended_streams.contains(&stream) {
            return;
        }
        if self.ended_streams.len() == ENDED_KEPT {
            self.ended_streams.pop_front();
        }
        self.ended_streams.push_back(stream);
    }

    /// Tell a waiting reader the stream has ended, once nothing is left to read.
    fn end_reader(&mut self, stream: u64) {
        if let Some(outcome) = self.end_of(StreamId(stream)) {
            if let Some(PendingRead(reply)) = self.pending_reads.remove(&stream) {
                let _ = reply.try_send(outcome);
            }
        }
    }

    /// Hand buffered bytes to a reader that is waiting for them. With nobody waiting they stay
    /// buffered for the next `recv`: taking them out here would drop them.
    fn wake_reader(&mut self, stream: u64) {
        if !self.pending_reads.contains_key(&stream) {
            return;
        }
        let Some(recv) = self.mux.recv_side(StreamId(stream)) else {
            return;
        };
        let Some(bytes) = recv.take() else { return };
        let granted = recv.window_update();
        if let Some(PendingRead(reply)) = self.pending_reads.remove(&stream) {
            let _ = reply.try_send(Ok(Some(bytes)));
        }
        self.grant_window(StreamId(stream), granted);
    }

    /// Whether everything written to the stream has been acknowledged, its end included.
    fn stream_flushed(&mut self, stream: StreamId) -> bool {
        let queued = self
            .write_queue
            .get(&stream.0)
            .is_some_and(|q| !q.chunks.is_empty());
        if queued {
            return false;
        }
        self.mux
            .send_side(stream)
            .is_none_or(|send| send.is_finished())
    }

    /// Answer every flush whose stream has now been acknowledged in full.
    fn answer_flushes(&mut self) {
        if self.flushing.is_empty() {
            return;
        }
        let ids: Vec<u64> = self.flushing.keys().copied().collect();
        for id in ids {
            if self.stream_flushed(StreamId(id)) {
                for waiter in self.flushing.remove(&id).unwrap_or_default() {
                    let _ = waiter.try_send(true);
                }
            }
        }
    }

    fn best_route_name(&self) -> String {
        let refs: Vec<&Arc<dyn Link>> = self.links.iter().collect();
        crate::link::best_route(&refs)
            .map(|l| l.kind().as_str().to_string())
            .unwrap_or_default()
    }

    fn probe(&mut self) {
        let now = Instant::now();
        for link in self.links.clone() {
            let due = self
                .last_probe
                .get(&link.id())
                .map(|t| now.duration_since(*t) >= PROBE_EVERY)
                .unwrap_or(true);
            if !due {
                continue;
            }
            self.last_probe.insert(link.id(), now);
            // Once per probe round: the loss and throughput estimates are over the last round.
            link.stats().refresh_loss();
            link.stats().refresh_bandwidth();
            // The nonce carries the route, so the answer is credited to the route it came from.
            let nonce = now_micros() ^ ((link.id() as u64) << 40);
            self.pings.insert(nonce, (link.id(), now));
            link.stats().probe_sent();
            let body = Self::encode(&Ping {
                nonce,
                sent_us: now_micros(),
            });
            let seq = self.next_seq();
            let frame = Frame {
                version: self.version,
                kind: kind::PING,
                flags: 0,
                seq,
                body,
            };
            let _ = link.send(&frame);
        }
        // A ping whose answer never came is a miss; a route that misses several in a row is down
        // until a frame arrives on it again.
        let stale: Vec<u64> = self
            .pings
            .iter()
            .filter(|(_, (_, sent))| now.duration_since(*sent) > RESEND_AFTER * 4)
            .map(|(nonce, _)| *nonce)
            .collect();
        for nonce in stale {
            let Some((route, _)) = self.pings.remove(&nonce) else {
                continue;
            };
            let misses = self.misses.entry(route).or_default();
            *misses += 1;
            if *misses >= MISSES_DOWN {
                if let Some(link) = self.links.iter().find(|l| l.id() == route) {
                    tracing::trace!(
                        "[overlay session] {}: route {} marked down (no pong)",
                        self.peer_node_id,
                        link.kind().as_str()
                    );
                    link.stats().mark_down();
                }
            }
        }
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// A counter shared with the application side of a stream, for byte accounting.
pub type StreamBytes = Arc<AtomicU64>;

/// Increase a shared byte counter.
pub fn count(bytes: &StreamBytes, n: u64) {
    bytes.fetch_add(n, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeIdentity;
    use crate::link::{Link, Pipe, PipeLink, RouteKind, RouteStats};

    type Queue = Arc<parking_lot::Mutex<std::collections::VecDeque<Vec<u8>>>>;

    /// Two ends of an in-memory link: each end writes into the queue the other end reads.
    fn link_pair(id: u32) -> (Arc<PipeLink>, Arc<PipeLink>) {
        let a_to_b: Queue = Default::default();
        let b_to_a: Queue = Default::default();
        let end = |out: Queue, inbox: Queue| Pipe {
            write: Box::new(move |bytes| {
                out.lock().push_back(bytes);
                Ok(())
            }),
            incoming: Box::new(move || Ok(inbox.lock().pop_front())),
            close: Box::new(|| {}),
        };
        (
            PipeLink::new(
                id,
                RouteKind::Direct,
                "pipe",
                end(a_to_b.clone(), b_to_a.clone()),
            ),
            PipeLink::new(id, RouteKind::Direct, "pipe", end(b_to_a, a_to_b)),
        )
    }

    /// The same link, with a switch: while `cut` is set, nothing written reaches the other end and nothing arrives
    /// from it. That is what an unresponsive peer looks like from here: its acknowledgements never come.
    fn switchable_link_pair(
        id: u32,
        cut: Arc<std::sync::atomic::AtomicBool>,
    ) -> (Arc<PipeLink>, Arc<PipeLink>) {
        let a_to_b: Queue = Default::default();
        let b_to_a: Queue = Default::default();
        let end = |out: Queue, inbox: Queue, cut: Arc<std::sync::atomic::AtomicBool>| {
            let cut_write = cut.clone();
            Pipe {
                write: Box::new(move |bytes| {
                    if !cut_write.load(Ordering::Relaxed) {
                        out.lock().push_back(bytes);
                    }
                    Ok(())
                }),
                incoming: Box::new(move || {
                    if cut.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    Ok(inbox.lock().pop_front())
                }),
                close: Box::new(|| {}),
            }
        };
        (
            PipeLink::new(
                id,
                RouteKind::Direct,
                "pipe",
                end(a_to_b.clone(), b_to_a.clone(), cut.clone()),
            ),
            PipeLink::new(id, RouteKind::Direct, "pipe", end(b_to_a, a_to_b, cut)),
        )
    }

    fn setup(me: &NodeIdentity, peer: &NodeIdentity) -> SessionSetup {
        SessionSetup {
            peer_node_id: peer.node_id().to_string(),
            peer_name: peer.name().to_string(),
            identity: me.clone(),
            services: Vec::new(),
            max_version: protocol::VERSION_CURRENT as u8,
            ext: Vec::new(),
        }
    }

    /// Waits for the next stream the peer asks to open, accepts it, and returns its id.
    async fn accept_next_open(
        desk: &SessionHandle,
        events: &mut mpsc::UnboundedReceiver<SessionEvent>,
    ) -> Option<StreamId> {
        while let Some(event) = events.recv().await {
            if let SessionEvent::OpenRequest {
                stream, service, ..
            } = event
            {
                return desk
                    .authorize(stream, service, true, String::new())
                    .await
                    .ok()
                    .map(|_| stream);
            }
        }
        None
    }

    /// Reads the next bytes the desktop gets on a stream, or gives up after a few seconds.
    async fn next_bytes(desk: &SessionHandle, stream: StreamId) -> Option<Vec<u8>> {
        tokio::time::timeout(Duration::from_secs(5), desk.recv(stream))
            .await
            .ok()?
            .ok()?
    }

    /// A peer process restarts and its new session comes up on a fresh route, while the desktop
    /// keeps the session it had with the old process. The new process numbers its control frames
    /// from the start again, so its open must not be taken for a resend of the old one.
    #[tokio::test]
    async fn a_restarted_peer_is_heard_on_the_session_it_comes_back_to() {
        let desk_id = NodeIdentity::generate("desktop");
        let phone_id = NodeIdentity::generate("phone");

        let (desk_events_tx, mut desk_events) = mpsc::unbounded_channel();
        let (old_route, phone_old_end) = link_pair(1);
        let desk = spawn(
            setup(&desk_id, &phone_id),
            vec![old_route.clone() as Arc<dyn Link>],
            desk_events_tx,
        )
        .await;

        // The first phone process opens a stream, and the desktop accepts it.
        let (phone_old_tx, _phone_old_events) = mpsc::unbounded_channel();
        let phone_first = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_old_end as Arc<dyn Link>],
            phone_old_tx,
        )
        .await;
        let first = tokio::spawn(async move { phone_first.open("cfs").await });
        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await;
        assert!(
            accepted.is_ok_and(|id| id.is_some()),
            "the first open reaches the desktop"
        );
        assert!(
            first.await.expect("join").is_ok(),
            "the first open is accepted"
        );

        // The old process is gone, so its route carries nothing more. The desktop's session
        // stays up and takes the restarted phone on a new route.
        old_route.mark_down();
        let (new_route, phone_new_end) = link_pair(2);
        desk.add_link(new_route as Arc<dyn Link>).await;
        let (phone_new_tx, _phone_new_events) = mpsc::unbounded_channel();
        let phone_restarted = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_new_end as Arc<dyn Link>],
            phone_new_tx,
        )
        .await;
        let second = tokio::spawn(async move { phone_restarted.open("cfs").await });

        let heard = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await;
        assert!(
            heard.is_ok_and(|id| id.is_some()),
            "the desktop hears the restarted peer's open"
        );
        assert!(
            second.await.expect("join").is_ok(),
            "the restarted peer's open is accepted"
        );
    }

    /// A route that refuses every frame it is offered, as a route whose queue is full does. It
    /// counts the attempts, so a test can show the session tried it before it fell back.
    struct RefusingLink {
        stats: Arc<RouteStats>,
        attempts: AtomicU64,
    }

    impl Link for RefusingLink {
        fn kind(&self) -> RouteKind {
            RouteKind::Direct
        }

        fn id(&self) -> u32 {
            1
        }

        fn stats(&self) -> &Arc<RouteStats> {
            &self.stats
        }

        fn send(&self, _frame: &Frame) -> Result<()> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            Err(OverlayError::Other("the route's queue is full".into()))
        }

        fn try_recv(&self) -> Option<Frame> {
            None
        }

        fn is_up(&self) -> bool {
            true
        }

        fn mark_down(&self) {
            self.stats.mark_down();
        }

        fn describe(&self) -> String {
            "refusing".into()
        }
    }

    /// Reads from `stream` until `len` bytes have arrived, or the stream stops producing them.
    async fn read_all(desk: &SessionHandle, stream: StreamId, len: usize) -> Vec<u8> {
        let mut got = Vec::with_capacity(len);
        while got.len() < len {
            match next_bytes(desk, stream).await {
                Some(chunk) if !chunk.is_empty() => got.extend(chunk),
                _ => break,
            }
        }
        got
    }

    /// A desktop and a phone on one in-memory link, with a stream the phone opened and the desktop accepted.
    /// The desktop's event receiver is returned too, so the session can keep reporting events.
    async fn open_stream_pair() -> (
        SessionHandle,
        SessionHandle,
        StreamId,
        mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        let (route, phone_end) = link_pair(3);
        open_stream_pair_over(route, phone_end).await
    }

    /// The same pair, over the link ends given.
    async fn open_stream_pair_over(
        route: Arc<PipeLink>,
        phone_end: Arc<PipeLink>,
    ) -> (
        SessionHandle,
        SessionHandle,
        StreamId,
        mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        let desk_id = NodeIdentity::generate("desktop");
        let phone_id = NodeIdentity::generate("phone");
        let (desk_events_tx, mut desk_events) = mpsc::unbounded_channel();
        let desk = spawn(
            setup(&desk_id, &phone_id),
            vec![route as Arc<dyn Link>],
            desk_events_tx,
        )
        .await;
        let (phone_tx, _phone_events) = mpsc::unbounded_channel();
        let phone = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_end as Arc<dyn Link>],
            phone_tx,
        )
        .await;
        let open = tokio::spawn(async move {
            let stream = phone.open("cfs").await;
            (phone, stream)
        });
        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await
        .expect("the open reaches the desktop")
        .expect("the desktop accepts it");
        let (phone, opened) = open.await.expect("join");
        let stream = opened.expect("the open is accepted");
        assert_eq!(stream, accepted);
        (desk, phone, stream, desk_events)
    }

    /// A session that ends while a read waits is an error to that read. Silence is not the end of the stream:
    /// nothing says the stream was complete, so the reader must not take it for a finished transfer.
    #[tokio::test]
    async fn a_read_waiting_when_the_session_ends_is_an_error_not_the_end() {
        let (desk, _phone, stream, _events) = open_stream_pair().await;
        let (outcome, ()) = tokio::join!(desk.recv(stream), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            desk.shutdown().await;
        });
        let err = outcome.expect_err("the session ended before the stream did");
        assert!(matches!(err, OverlayError::Closed(_)), "got {err:?}");
    }

    /// The peer's CLOSE is the explicit end of a stream, so a read waiting on it gets the end, not an error.
    #[tokio::test]
    async fn a_read_waiting_when_the_peer_closes_the_stream_gets_the_end() {
        let (desk, phone, stream, _events) = open_stream_pair().await;
        let (outcome, ()) = tokio::join!(desk.recv(stream), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            phone.close(stream).await;
        });
        assert_eq!(outcome.expect("the session is still up"), None);
    }

    /// Our own close is also an explicit end: a read waiting on the stream on this side ends cleanly.
    #[tokio::test]
    async fn a_read_waiting_when_we_close_the_stream_gets_the_end() {
        let (desk, _phone, stream, _events) = open_stream_pair().await;
        let (outcome, ()) = tokio::join!(desk.recv(stream), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            desk.close(stream).await;
        });
        assert_eq!(outcome.expect("the session is still up"), None);
    }

    /// Everything written before a close reaches the peer, even what the window held back: the close flushes first.
    #[tokio::test]
    async fn a_close_delivers_every_byte_written_before_it() {
        let (desk, phone, stream, _events) = open_stream_pair().await;
        // Many windows' worth, so most of it is still queued when the close is asked for.
        let data: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let expected = data.clone();
        let writer = async {
            desk.send(stream, data, false)
                .await
                .expect("the session is up");
            desk.close(stream).await;
        };
        let reader = async {
            let mut got = Vec::new();
            while let Some(chunk) = phone.recv(stream).await.expect("the session is up") {
                got.extend_from_slice(&chunk);
            }
            got
        };
        let ((), got) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(writer, reader)
        })
        .await
        .expect("the transfer finishes");
        assert_eq!(
            got.len(),
            expected.len(),
            "every byte arrives before the end"
        );
        assert!(got == expected, "and they arrive in order");
    }

    /// A refusal is an error to the reader, not the end: nothing says the stream was complete.
    #[tokio::test]
    async fn a_stream_closed_with_a_refusal_reads_as_an_error() {
        let (desk, phone, stream, _events) = open_stream_pair().await;
        let (outcome, ()) = tokio::join!(phone.recv(stream), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            desk.close_now(stream, "refused", "the service did not take the stream")
                .await;
        });
        let err = outcome.expect_err("a refusal is not the end of the stream");
        assert!(matches!(err, OverlayError::Closed(_)), "got {err:?}");
        assert!(
            err.to_string().contains("refused"),
            "the reason is kept: {err}"
        );
        assert!(phone.recv(stream).await.is_err(), "and it stays an error");
    }

    /// Bytes that arrived before a reset are read first; the error comes after them.
    #[tokio::test]
    async fn bytes_before_a_reset_are_read_before_the_error() {
        let (desk, phone, stream, _events) = open_stream_pair().await;
        desk.send(stream, b"partial".to_vec(), false)
            .await
            .expect("the session is up");
        tokio::time::sleep(Duration::from_millis(100)).await;
        desk.close_now(stream, "reset", "gave up").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            phone.recv(stream).await.expect("the bytes come first"),
            Some(b"partial".to_vec())
        );
        assert!(phone.recv(stream).await.is_err(), "then the reset");
    }

    /// A read on a stream the session never had is an error, not a quiet end.
    #[tokio::test]
    async fn a_read_on_a_stream_that_was_never_open_is_an_error() {
        let (desk, _phone, _stream, _events) = open_stream_pair().await;
        let err = desk
            .recv(StreamId(999_999))
            .await
            .expect_err("nothing was ever open on that stream");
        assert!(matches!(err, OverlayError::Closed(_)), "got {err:?}");
    }

    /// Our own clean close: a read afterwards is the end, as it was before.
    #[tokio::test]
    async fn a_read_after_our_own_clean_close_is_the_end() {
        let (desk, _phone, stream, _events) = open_stream_pair().await;
        desk.close(stream).await;
        assert_eq!(
            desk.recv(stream).await.expect("the session is still up"),
            None
        );
    }

    /// A stream we reset is an error for our own reader too.
    #[tokio::test]
    async fn a_read_after_we_reset_the_stream_is_an_error() {
        let (desk, _phone, stream, _events) = open_stream_pair().await;
        desk.close_now(stream, "reset", "gave up").await;
        assert!(desk.recv(stream).await.is_err());
    }

    /// A close that cannot be flushed because the peer stopped answering gives up after `FLUSH_TIMEOUT`, and ends
    /// the stream with a reset. The peer's reader must see that error once it is reachable again. A clean end here
    /// would tell it the stream was complete when the bytes behind it were never acknowledged.
    #[tokio::test]
    async fn a_close_against_an_unresponsive_peer_resets_the_stream_instead_of_ending_it() {
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (route, phone_end) = switchable_link_pair(3, cut.clone());
        let (desk, phone, stream, _events) = open_stream_pair_over(route, phone_end).await;

        // The peer stops answering, and the desktop writes: nothing it sends can be acknowledged.
        cut.store(true, Ordering::Relaxed);
        desk.send(stream, b"never acknowledged".to_vec(), false)
            .await
            .expect("the write is queued");

        // The close waits for the flush, which cannot finish while the peer is silent. It must give up on its own,
        // after FLUSH_TIMEOUT, and not hang.
        let started = tokio::time::Instant::now();
        desk.close(stream).await;
        let waited = started.elapsed();
        assert!(
            waited >= FLUSH_TIMEOUT,
            "the close returned after {waited:?}, before the flush could have timed out"
        );
        assert!(
            waited < FLUSH_TIMEOUT + Duration::from_secs(5),
            "the close took {waited:?}: it did not give up after FLUSH_TIMEOUT"
        );

        // The peer is reachable again. The reset is a control frame, so it is resent until the peer acknowledges it.
        cut.store(false, Ordering::Relaxed);
        let end = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match phone.recv(stream).await {
                    // Bytes that made it through before the reset are read first.
                    Ok(Some(_)) => {}
                    other => return other.map(|_| ()),
                }
            }
        })
        .await
        .expect("the peer's reader gets an answer");
        assert!(
            end.is_err(),
            "the peer read a clean end of a stream that was never flushed: {end:?}"
        );
    }

    /// A route that refuses a frame must not stop the session. The frame goes out on the next
    /// live route, so both sides get their bytes, and the refusing route is tried first.
    #[tokio::test]
    async fn a_route_that_refuses_a_frame_hands_it_to_the_next_route() {
        let desk_id = NodeIdentity::generate("desktop");
        let phone_id = NodeIdentity::generate("phone");

        let refusing = Arc::new(RefusingLink {
            stats: Arc::new(RouteStats::new(RouteKind::Direct)),
            attempts: AtomicU64::new(0),
        });
        let (working, phone_end) = link_pair(2);

        let (desk_events_tx, mut desk_events) = mpsc::unbounded_channel();
        let desk = spawn(
            setup(&desk_id, &phone_id),
            vec![refusing.clone() as Arc<dyn Link>, working as Arc<dyn Link>],
            desk_events_tx,
        )
        .await;
        let (phone_tx, _phone_events) = mpsc::unbounded_channel();
        let phone = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_end as Arc<dyn Link>],
            phone_tx,
        )
        .await;

        let open = tokio::spawn(async move {
            let stream = phone.open("cfs").await;
            (phone, stream)
        });
        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await;
        let stream = accepted
            .expect("the open reaches the desktop")
            .expect("the desktop accepts it");
        let (phone, opened) = open.await.expect("join");
        assert_eq!(opened.expect("the open is accepted"), stream);

        // Phone to desktop. The desktop's replies (window updates, acknowledgements) go out on
        // the refusing route first and must fall back to the working one.
        let upload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        phone
            .send(stream, upload.clone(), false)
            .await
            .expect("the upload goes out");
        assert!(
            read_all(&desk, stream, upload.len()).await == upload,
            "the desktop gets every uploaded byte"
        );

        // Desktop to phone. The desktop's own data frames fall back the same way.
        let download: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
        desk.send(stream, download.clone(), false)
            .await
            .expect("the download goes out");
        assert!(
            read_all(&phone, stream, download.len()).await == download,
            "the phone gets every downloaded byte"
        );

        assert!(
            refusing.attempts.load(Ordering::Relaxed) > 0,
            "the refusing route was tried before the session fell back"
        );
    }

    /// A peer process restarts and numbers its streams from the start again. The desktop still
    /// holds the streams of the process it replaced, so the new process's first stream must not
    /// land on one of them: its bytes would be taken for resends of data the desktop already has.
    #[tokio::test]
    async fn a_restarted_peer_first_stream_delivers_its_bytes() {
        let desk_id = NodeIdentity::generate("desktop");
        let phone_id = NodeIdentity::generate("phone");

        let (desk_events_tx, mut desk_events) = mpsc::unbounded_channel();
        let (old_route, phone_old_end) = link_pair(1);
        let desk = spawn(
            setup(&desk_id, &phone_id),
            vec![old_route.clone() as Arc<dyn Link>],
            desk_events_tx,
        )
        .await;

        // The first phone process opens a stream and sends on it.
        let (phone_old_tx, _phone_old_events) = mpsc::unbounded_channel();
        let phone_first = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_old_end as Arc<dyn Link>],
            phone_old_tx,
        )
        .await;
        let open = tokio::spawn(async move {
            let stream = phone_first.open("cfs").await;
            (phone_first, stream)
        });
        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await;
        let first = accepted
            .expect("the first open reaches the desktop")
            .expect("the desktop accepts it");
        let (phone_first, opened) = open.await.expect("join");
        assert_eq!(opened.expect("the first open is accepted"), first);
        phone_first
            .send(first, b"first".to_vec(), false)
            .await
            .expect("the first send goes out");
        assert_eq!(
            next_bytes(&desk, first).await,
            Some(b"first".to_vec()),
            "the desktop reads the first stream"
        );

        // The old process is gone. The desktop keeps its session and takes the restarted phone
        // on a new route.
        phone_first.shutdown().await;
        old_route.mark_down();
        let (new_route, phone_new_end) = link_pair(2);
        desk.add_link(new_route as Arc<dyn Link>).await;
        let (phone_new_tx, _phone_new_events) = mpsc::unbounded_channel();
        let phone_restarted = spawn(
            setup(&phone_id, &desk_id),
            vec![phone_new_end as Arc<dyn Link>],
            phone_new_tx,
        )
        .await;
        let open = tokio::spawn(async move {
            let stream = phone_restarted.open("cfs").await;
            (phone_restarted, stream)
        });
        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            accept_next_open(&desk, &mut desk_events),
        )
        .await;
        let second = accepted
            .expect("the desktop hears the restarted peer's open")
            .expect("the desktop accepts it");
        let (phone_restarted, opened) = open.await.expect("join");
        assert_eq!(
            opened.expect("the restarted peer's open is accepted"),
            second
        );
        phone_restarted
            .send(second, b"second".to_vec(), false)
            .await
            .expect("the restarted send goes out");
        assert_eq!(
            next_bytes(&desk, second).await,
            Some(b"second".to_vec()),
            "the desktop reads the restarted peer's bytes"
        );
    }

    const STREAM: u64 = 1;

    /// The route's round trip, set by the test rather than measured.
    const ROUND_TRIP: Duration = Duration::from_secs(10);

    /// A session with no links, for driving the acknowledgement logic on its own. Ages are set
    /// by the tests, so no result depends on how fast the machine runs.
    fn session() -> Session {
        let (events, _rx) = mpsc::unbounded_channel();
        Session {
            peer_node_id: "peer".to_owned(),
            links: Vec::new(),
            wake: Arc::new(tokio::sync::Notify::new()),
            mux: Mux::with_parity(false),
            last_probe: HashMap::new(),
            cc: HashMap::new(),
            inflight: std::collections::BTreeMap::new(),
            outbox: std::collections::VecDeque::new(),
            retx_queue: std::collections::VecDeque::new(),
            retx_pending: std::collections::HashSet::new(),
            dup_acks: HashMap::new(),
            recover: HashMap::new(),
            last_ack: HashMap::new(),
            high_sack: HashMap::new(),
            pace_at: None,
            pings: HashMap::new(),
            misses: HashMap::new(),
            pending_reads: HashMap::new(),
            write_queue: HashMap::new(),
            pending_opens: HashMap::new(),
            awaiting_open: HashMap::new(),
            services: Vec::new(),
            local: Hello {
                min_version: 0,
                max_version: 0,
                node_id: String::new(),
                name: String::new(),
                services: Vec::new(),
                ext: Vec::new(),
                nonce: [0; 16],
            },
            ctrl_unacked: std::collections::BTreeMap::new(),
            ctrl_seen: ReplayWindow::new(CONTROL_WINDOW),
            peer_hello_nonce: None,
            flushing: HashMap::new(),
            ended_streams: std::collections::VecDeque::new(),
            version: 0,
            frame_seq: 0,
            ready: false,
            stopped: false,
            events,
            handle_services: Arc::new(parking_lot::RwLock::new(Vec::new())),
            handle_name: Arc::new(parking_lot::RwLock::new(String::new())),
            handle_routes: Arc::new(parking_lot::RwLock::new(Vec::new())),
            handle_version: Arc::new(parking_lot::RwLock::new(0)),
        }
    }

    /// Puts a frame of stream 1 on the wire on route 0, sent `age` ago.
    fn put(s: &mut Session, seq: u64, age: Duration, retx: bool) {
        let sent_at = Instant::now() - age;
        s.inflight.insert(
            (STREAM, seq),
            InFlight {
                route: 0,
                cost: 1,
                sent_at,
                retx,
            },
        );
    }

    /// Stream 1 after a loss: frame 3 was the newest on the wire when frame 2 was lost, so the
    /// stream is in recovery up to 4. Frames 0 and 1 are resends that the next acknowledgement
    /// covers. A resend gives no round-trip sample, so the route keeps the round trip set here.
    fn gap_at_two(edge_age: Duration, edge_resent: bool) -> Session {
        let mut s = session();
        s.cc.entry(0).or_default().on_rtt(ROUND_TRIP);
        s.recover.insert(STREAM, 4);
        put(&mut s, 0, Duration::ZERO, true);
        put(&mut s, 1, Duration::ZERO, true);
        put(&mut s, 2, edge_age, edge_resent);
        put(&mut s, 3, Duration::ZERO, false);
        s
    }

    /// The partial acknowledgement stops at a frame that is still on its way: it is younger than
    /// a round trip, so the peer may simply not have it yet.
    #[test]
    fn a_partial_ack_does_not_give_up_on_a_young_frame() {
        let mut s = gap_at_two(Duration::ZERO, false);

        s.on_ack(STREAM, 2, &[(3, 4)]);

        assert!(s.inflight.contains_key(&(STREAM, 2)));
    }

    /// Nothing above the gap has arrived, so the acknowledgement may be a snapshot taken before
    /// the frames behind it did. An old frame is not lost on that evidence.
    #[test]
    fn a_partial_ack_with_no_later_frame_does_not_give_up_on_an_old_frame() {
        let mut s = gap_at_two(Duration::from_secs(20), false);

        s.on_ack(STREAM, 2, &[]);

        assert!(s.inflight.contains_key(&(STREAM, 2)));
    }

    /// A later frame has arrived and the gap frame has been out for longer than a round trip, so
    /// it was lost, and it is given up on now rather than at its timeout.
    #[test]
    fn a_partial_ack_gives_up_on_an_old_frame_that_a_later_one_overtook() {
        let mut s = gap_at_two(Duration::from_secs(20), false);

        s.on_ack(STREAM, 2, &[(3, 4)]);

        assert!(!s.inflight.contains_key(&(STREAM, 2)));
    }

    /// A resent frame's acknowledgement could be for either copy, so the partial rule leaves it
    /// to its own timeout. Its age is past a round trip, so only the resend check keeps it.
    #[test]
    fn a_partial_ack_leaves_a_resent_frame_to_its_timeout() {
        let mut s = gap_at_two(Duration::from_secs(15), true);

        s.on_ack(STREAM, 2, &[(3, 4)]);

        assert!(s.inflight.contains_key(&(STREAM, 2)));
    }
}
