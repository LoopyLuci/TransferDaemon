//! UDP relay client primitives: challenge fetch, PoW solving, registration,
//! keepalive, and raw forwarding. Shared by `RelayLane` and the daemon's
//! inbound relay handler.

use relayd::ghost::ghost_register;
use relayd::pow::PowChallenge;
use relayd::protocol::{encode, ChallengeMsg, ForwardMsg, KeepaliveMsg, RegisterMsg, Tag};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use transferd_crypto::ghostkey::{GhostCertificate, GhostKey};

/// Marker prefix for handshake payloads carried through the relay.
pub const PREFIX_HANDSHAKE: u8 = 0x01;
/// Marker prefix for encrypted chunk payloads carried through the relay.
pub const PREFIX_CHUNK: u8 = 0x02;

/// A UDP socket that speaks the `relayd` protocol.
///
/// Owns a socket, caches the current PoW challenge, and solves/verifies PoW
/// for register/forward/keepalive so callers stay simple.
///
/// Read-model: the registered `socket` is used exclusively for **sending**
/// datagrams and (after the streaming reader starts) receiving relayed
/// messages. Challenge fetches use a throwaway socket so they never race the
/// streaming reader for replies.
pub struct RelayClient {
    socket: Arc<UdpSocket>,
    relay_addr: SocketAddr,
    /// Cached challenge; refreshed on demand and by `keepalive_loop`.
    challenge: Mutex<Option<PowChallenge>>,
    /// Monotonic sequence for register/keepalive replay protection.
    reg_seq: AtomicU32,
    /// Sequence number of forwarded datagrams. Apart from `reg_seq`: counting datagrams there would carry it far ahead
    /// of the clock, and the relay would then refuse the registrations of a restarted node.
    forward_seq: AtomicU16,
    /// A ghost key credential (certificate + the ghost key's secret): registrations then carry it, for relays that
    /// admit only vouched-for identities (relayd::ghost).
    ghost: std::sync::Mutex<Option<(GhostCertificate, [u8; 32])>>,
    /// The proof of work last solved for each peer token, with the challenge it was solved against. A forward to the
    /// same peer then needs no new solve until the challenge changes.
    nonces: std::sync::Mutex<SolvedNonces>,
}

/// The proofs of work kept, by peer token: the challenge each was solved against (its bytes and difficulty), and the
/// nonce that solves it.
type SolvedNonces = std::collections::HashMap<[u8; 32], (([u8; 16], u32), u64)>;

/// Proofs of work kept at once: one per peer, for the challenge they were solved against.
const NONCES_KEPT: usize = 256;

/// A ghost key credential from the file `transferd-cli ghostkey finish` writes (a certificate line and a secret
/// line).
pub fn read_ghost_file(path: &std::path::Path) -> io::Result<(GhostCertificate, [u8; 32])> {
    let text = std::fs::read_to_string(path)?;
    let bad = |m: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {m}", path.display()),
        )
    };
    let cert_line = text
        .lines()
        .find(|l| l.starts_with("transferd-ghostcert-v1:"))
        .ok_or_else(|| bad("no certificate"))?;
    let cert = GhostCertificate::from_text(cert_line).map_err(|e| bad(&e.to_string()))?;
    let secret_hex = text
        .lines()
        .find_map(|l| l.strip_prefix("transferd-ghostsecret-v1:"))
        .ok_or_else(|| bad("no ghost key secret"))?;
    let bytes = hex::decode(secret_hex.trim()).map_err(|e| bad(&e.to_string()))?;
    let secret: [u8; 32] = bytes
        .try_into()
        .map_err(|_| bad("a ghost key secret is 32 bytes"))?;
    if GhostKey::from_secret(secret).public() != cert.ghost_public {
        return Err(bad("the secret is not the certified ghost key"));
    }
    Ok((cert, secret))
}

impl RelayClient {
    /// Bind a UDP socket (ephemeral local port) and seed the PoW challenge cache.
    pub async fn bind(relay_addr: SocketAddr) -> io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        widen_buffers(&socket);
        let socket = Arc::new(socket);
        let client = Self {
            socket,
            relay_addr,
            challenge: Mutex::new(None),
            // The relay accepts a registration or keepalive only with a sequence number newer than
            // the last one it saw for the token. Starting from the clock keeps a new client (after
            // a restart, or a retry with a fresh client) ahead of the one before it, as long as a
            // client sends less than one a second on average (it sends one every 30-45 s).
            reg_seq: AtomicU32::new(now_secs() as u32),
            forward_seq: AtomicU16::new(0),
            ghost: std::sync::Mutex::new(None),
            nonces: std::sync::Mutex::new(std::collections::HashMap::new()),
        };
        if let Some(path) = std::env::var_os("TRANSFERD_GHOST_FILE") {
            client.set_ghost(Some(read_ghost_file(std::path::Path::new(&path))?));
        }
        let _ = client.fetch_challenge().await; // seed cache (best-effort)
        Ok(client)
    }

    /// Register with a ghost key certificate from now on (`None`: plain registrations).
    pub fn set_ghost(&self, credential: Option<(GhostCertificate, [u8; 32])>) {
        if let Ok(mut g) = self.ghost.lock() {
            *g = credential;
        }
    }

    /// The underlying socket (for `recv_from` and cloning into background tasks).
    pub fn socket(&self) -> Arc<UdpSocket> {
        self.socket.clone()
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    /// Request the current PoW challenge from the relay and return it.
    ///
    /// Uses a throwaway socket so it never competes with the streaming reader
    /// that owns `self.socket`.
    pub async fn fetch_challenge(&self) -> io::Result<PowChallenge> {
        let temp = UdpSocket::bind("0.0.0.0:0").await?;
        let req = encode(
            Tag::Challenge,
            &ChallengeMsg {
                challenge: [0u8; 16],
                expires_at: 0,
                difficulty: 0,
            },
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut buf = [0u8; 512];
        let len = ask(&temp, &req, self.relay_addr, &mut buf)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "challenge request timed out"))?;

        let Some((tag, body)) = relayd::protocol::split(&buf[..len]) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad challenge frame",
            ));
        };
        if tag != Tag::Challenge {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected Challenge, got tag {tag:?}"),
            ));
        }
        let msg: ChallengeMsg = bincode::deserialize(body)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(PowChallenge {
            bytes: msg.challenge,
            expires_at: msg.expires_at,
            difficulty: msg.difficulty,
        })
    }

    /// Ensure the cached challenge is reasonably fresh, fetching if needed.
    pub async fn refresh_challenge(&self) -> io::Result<PowChallenge> {
        let now = now_secs();
        {
            let cached = self.challenge.lock().await;
            if let Some(c) = cached.as_ref() {
                if c.expires_at > now + 10 {
                    return Ok(c.clone());
                }
            }
        }
        match self.fetch_challenge().await {
            Ok(fresh) => {
                *self.challenge.lock().await = Some(fresh.clone());
                Ok(fresh)
            }
            // The relay did not answer this time (a lost datagram): the challenge we have is still
            // the best guess, and a message it no longer covers is refused and sent again later.
            Err(e) => match self.challenge.lock().await.clone() {
                Some(cached) => Ok(cached),
                None => Err(e),
            },
        }
    }

    /// A proof-of-work nonce for `token` against the relay's current challenge, for messages
    /// built outside this client.
    pub async fn pow_nonce(&self, token: [u8; 32]) -> io::Result<u64> {
        let challenge = self.refresh_challenge().await?;
        Ok(solve_pow(&challenge, &token))
    }

    /// Send a registration for `token` without waiting for the reply, for a caller whose own
    /// reader owns the socket. Registering again refreshes the relay's TTL, and after a relay
    /// restart it is what puts the token back in the table.
    pub async fn send_register(&self, token: [u8; 32]) -> io::Result<()> {
        let frame = self.register_frame(token).await?;
        self.socket.send_to(&frame, self.relay_addr).await?;
        Ok(())
    }

    async fn register_frame(&self, token: [u8; 32]) -> io::Result<Vec<u8>> {
        let challenge = self.refresh_challenge().await?;
        let nonce = solve_pow(&challenge, &token);
        let msg = RegisterMsg {
            session_token: token,
            pow_nonce: nonce,
            seq: self.next_seq(),
        };
        let ghost = self.ghost.lock().ok().and_then(|g| g.clone());
        match ghost {
            Some((cert, secret)) => encode(
                Tag::RegisterGhost,
                &ghost_register(msg, &cert, &GhostKey::from_secret(secret)),
            ),
            None => encode(Tag::Register, &msg),
        }
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }

    /// Register `token` with the relay (valid PoW for the current challenge).
    /// Returns the challenge seen in the reply (refreshes the cache).
    pub async fn register(&self, token: [u8; 32]) -> io::Result<PowChallenge> {
        // The relay replies with the current ChallengeMsg (or an ErrorMsg). Registering again is
        // harmless (it refreshes the TTL), so a lost datagram is simply asked again, each time
        // with a new sequence number (the relay refuses one it has seen).
        let mut buf = [0u8; 512];
        let mut answered = None;
        for _ in 0..5 {
            let frame = self.register_frame(token).await?;
            self.socket.send_to(&frame, self.relay_addr).await?;
            if let Ok(Ok((len, from))) = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                self.socket.recv_from(&mut buf),
            )
            .await
            {
                if from == self.relay_addr {
                    answered = Some(len);
                    break;
                }
            }
        }
        let len = answered
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "register timed out"))?;
        let frame = &buf[..len];
        let Some((tag, body)) = relayd::protocol::split(frame) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad register reply",
            ));
        };
        match tag {
            Tag::Challenge => {
                let msg: ChallengeMsg = bincode::deserialize(body)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                let c = PowChallenge {
                    bytes: msg.challenge,
                    expires_at: msg.expires_at,
                    difficulty: msg.difficulty,
                };
                *self.challenge.lock().await = Some(c.clone());
                Ok(c)
            }
            Tag::Error => {
                let msg: relayd::protocol::ErrorMsg = bincode::deserialize(body)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.detail))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected register reply",
            )),
        }
    }

    /// Send an opaque payload to the peer registered under `token`.
    pub async fn send_forward(&self, token: [u8; 32], payload: &[u8]) -> io::Result<()> {
        let challenge = self.refresh_challenge().await?;
        let nonce = self.forward_nonce(&challenge, &token);
        let seq = self.forward_seq.fetch_add(1, Ordering::Relaxed);
        let msg = ForwardMsg {
            session_token: token,
            pow_nonce: nonce,
            sender_seq: seq,
            ciphertext: payload.to_vec(),
        };
        let frame = encode(Tag::Forward, &msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.socket.send_to(&frame, self.relay_addr).await?;
        Ok(())
    }

    /// The proof of work for `token` against `challenge`. Solved once per challenge and peer, then kept: a forward costs
    /// a lookup rather than a search.
    fn forward_nonce(&self, challenge: &relayd::pow::PowChallenge, token: &[u8; 32]) -> u64 {
        let version = (challenge.bytes, challenge.difficulty);
        let known = self
            .nonces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(token)
            .copied();
        if let Some((known_version, nonce)) = known {
            if known_version == version {
                return nonce;
            }
        }
        let nonce = solve_pow(challenge, token);
        let mut nonces = self
            .nonces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if nonces.len() >= NONCES_KEPT {
            nonces.clear();
        }
        nonces.insert(*token, (version, nonce));
        nonce
    }

    /// Send a keepalive for `token` (refreshes the relay-side TTL).
    pub async fn send_keepalive(&self, token: [u8; 32]) -> io::Result<()> {
        let challenge = self.refresh_challenge().await?;
        let nonce = solve_pow(&challenge, &token);
        let msg = KeepaliveMsg {
            session_token: token,
            pow_nonce: nonce,
            seq: self.next_seq(),
        };
        let frame = encode(Tag::Keepalive, &msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.socket.send_to(&frame, self.relay_addr).await?;
        Ok(())
    }

    /// Spawn a background keepalive loop for `token` (every 45s, TTL is 90s).
    pub fn spawn_keepalive_loop(self: &Arc<Self>, token: [u8; 32]) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(45));
            ticker.tick().await; // first tick fires immediately; skip it
            loop {
                ticker.tick().await;
                if this.send_keepalive(token).await.is_err() {
                    // Transient UDP failure; retry next tick.
                }
            }
        });
    }

    fn next_seq(&self) -> u32 {
        self.reg_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }
}

/// Ask for 4 MiB socket buffers. A relayed stream sends a window's worth of datagrams at once, and
/// the system's default (64 KiB on Windows) drops most of a burst, which only the resend timer
/// repairs. Best effort: a system that refuses keeps its default.
pub fn widen_buffers(socket: &UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    let _ = sock.set_recv_buffer_size(4 << 20);
    let _ = sock.set_send_buffer_size(4 << 20);
}

/// Send `request` and wait for one datagram back, sending again every second for up to five:
/// a UDP request or its answer can be lost, and both of the ones made here are safe to repeat.
async fn ask(
    socket: &UdpSocket,
    request: &[u8],
    to: SocketAddr,
    buf: &mut [u8],
) -> io::Result<usize> {
    for _ in 0..5 {
        socket.send_to(request, to).await?;
        match tokio::time::timeout(std::time::Duration::from_secs(1), socket.recv_from(buf)).await {
            Ok(Ok((len, from))) if from == to => return Ok(len),
            // Something else (or an ICMP-driven error on Windows): ask again.
            Ok(_) | Err(_) => continue,
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "no answer"))
}

/// Solve hashcash PoW for `token` against `challenge` (iterative BLAKE3).
fn solve_pow(challenge: &PowChallenge, token: &[u8; 32]) -> u64 {
    if challenge.difficulty == 0 {
        return 0;
    }
    let mut nonce = 0u64;
    loop {
        if relayd::pow::leading_zeros(challenge.difficulty, &challenge.bytes, token, nonce) {
            return nonce;
        }
        nonce = nonce.wrapping_add(1);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
use crate::lanes::relay_ws_client::RelayForward;

#[async_trait::async_trait]
impl RelayForward for RelayClient {
    async fn relay_send_forward(&self, token: [u8; 32], payload: &[u8]) -> std::io::Result<()> {
        self.send_forward(token, payload).await
    }
}

#[cfg(test)]
mod ghost_tests {
    use super::*;
    use relayd::ghost::GhostPolicy;
    use relayd::protocol::{split, ErrorMsg, GhostRegisterMsg};
    use relayd::relay::Relay;
    use transferd_crypto::ghostkey::Issuer;

    /// A relay running relayd's own logic on a local UDP socket: the challenge, plain and ghost registrations.
    async fn relay_with(policy: GhostPolicy) -> (SocketAddr, Arc<Mutex<Relay>>) {
        let sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let addr = sock.local_addr().expect("addr");
        let mut r = Relay::new(0, 60, 1024);
        r.set_ghost_policy(policy);
        let relay = Arc::new(Mutex::new(r));
        let state = relay.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                let Some((tag, body)) = split(&buf[..n]) else {
                    continue;
                };
                let mut r = state.lock().await;
                let outcome = match tag {
                    Tag::Challenge => Ok(()),
                    Tag::Register => bincode::deserialize::<RegisterMsg>(body)
                        .map_err(|e| e.to_string())
                        .and_then(|m| r.register(&m, src).map_err(|e| e.to_string())),
                    Tag::RegisterGhost => bincode::deserialize::<GhostRegisterMsg>(body)
                        .map_err(|e| e.to_string())
                        .and_then(|m| r.register_ghost(&m, src).map_err(|e| e.to_string())),
                    _ => continue,
                };
                let reply = match outcome {
                    Ok(()) => {
                        let c = r.current_challenge();
                        encode(
                            Tag::Challenge,
                            &ChallengeMsg {
                                challenge: c.bytes,
                                expires_at: c.expires_at,
                                difficulty: c.difficulty,
                            },
                        )
                    }
                    Err(detail) => encode(
                        Tag::Error,
                        &ErrorMsg {
                            code: relayd::protocol::ErrorCode::GhostRejected,
                            seq: 0,
                            detail,
                        },
                    ),
                }
                .expect("encode");
                let _ = sock.send_to(&reply, src).await;
            }
        });
        (addr, relay)
    }

    #[tokio::test]
    async fn registers_with_a_ghost_key_where_one_is_required() {
        let issuer = Issuer::generate("test relay", "member", 2048).expect("issuer");
        let me = GhostKey::generate();
        let (blinded, state) = me.blind_request(&issuer.public).expect("blind");
        let cert = me
            .finish(
                &issuer.public,
                state,
                &issuer.sign_blinded(&blinded).expect("sign"),
            )
            .expect("finish");
        let policy = GhostPolicy {
            issuers: vec![issuer.public.clone()],
            required: true,
            max_sessions_per_key: 8,
        };
        let (addr, relay) = relay_with(policy).await;

        let plain = RelayClient::bind(addr).await.expect("client");
        let refused = plain
            .register([7; 32])
            .await
            .expect_err("a plain registration is refused");
        assert!(refused.to_string().contains("ghost"), "{refused}");

        let vouched = RelayClient::bind(addr).await.expect("client");
        vouched.set_ghost(Some((cert.clone(), me.secret())));
        vouched
            .register([8; 32])
            .await
            .expect("a ghost registration is admitted");
        assert_eq!(relay.lock().await.active_count(), 1);

        // the credential file `transferd-cli ghostkey finish` writes
        let dir = std::env::temp_dir().join(format!("tdghost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let f = dir.join("me.ghost");
        std::fs::write(
            &f,
            format!(
                "{}
transferd-ghostsecret-v1:{}
",
                cert.to_text(),
                hex::encode(me.secret())
            ),
        )
        .expect("write");
        let (c2, s2) = read_ghost_file(&f).expect("read");
        assert_eq!(c2, cert);
        assert_eq!(s2, me.secret());
        std::fs::write(
            &f,
            format!(
                "{}
transferd-ghostsecret-v1:{}
",
                cert.to_text(),
                hex::encode(GhostKey::generate().secret())
            ),
        )
        .expect("write");
        assert!(
            read_ghost_file(&f).is_err(),
            "a secret that isn't the certified key"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod nonce_tests {
    use super::*;

    /// A client that never talks to a relay: the nonce cache is all these tests touch.
    async fn client() -> RelayClient {
        RelayClient {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind")),
            relay_addr: "127.0.0.1:9".parse().expect("addr"),
            challenge: Mutex::new(None),
            reg_seq: AtomicU32::new(0),
            forward_seq: AtomicU16::new(0),
            ghost: std::sync::Mutex::new(None),
            nonces: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn challenge(bytes: u8, difficulty: u32) -> PowChallenge {
        PowChallenge {
            bytes: [bytes; 16],
            expires_at: u64::MAX,
            difficulty,
        }
    }

    #[tokio::test]
    async fn a_second_forward_to_a_peer_reuses_the_cached_nonce() {
        let client = client().await;
        let token = [3u8; 32];
        let ch = challenge(1, 6);
        let first = client.forward_nonce(&ch, &token);
        assert!(
            ch.verify(&token, first),
            "the nonce solved for this challenge verifies"
        );

        // Plant a nonce that does not verify. If the next call returns it, the cache answered and no search ran.
        let planted = (0u64..)
            .find(|&n| !ch.verify(&token, n))
            .expect("an invalid nonce");
        client
            .nonces
            .lock()
            .unwrap()
            .insert(token, ((ch.bytes, ch.difficulty), planted));
        assert_eq!(
            client.forward_nonce(&ch, &token),
            planted,
            "a forward reuses the cached nonce"
        );
    }

    #[tokio::test]
    async fn a_new_challenge_is_solved_again() {
        let client = client().await;
        let token = [4u8; 32];
        let old = challenge(1, 6);
        let planted = (0u64..)
            .find(|&n| !old.verify(&token, n))
            .expect("an invalid nonce");
        client
            .nonces
            .lock()
            .unwrap()
            .insert(token, ((old.bytes, old.difficulty), planted));

        // The relay rotated its challenge: the planted nonce belongs to the old one and must not be sent.
        let fresh = challenge(2, 6);
        let nonce = client.forward_nonce(&fresh, &token);
        assert!(
            fresh.verify(&token, nonce),
            "the nonce is solved against the new challenge"
        );
        assert_eq!(
            client.forward_nonce(&fresh, &token),
            nonce,
            "and then kept for it"
        );
    }

    #[tokio::test]
    async fn each_peer_keeps_its_own_nonce() {
        let client = client().await;
        let ch = challenge(5, 6);
        let (a, b) = ([5u8; 32], [6u8; 32]);
        let na = client.forward_nonce(&ch, &a);
        let nb = client.forward_nonce(&ch, &b);
        assert!(ch.verify(&a, na) && ch.verify(&b, nb));
        assert_eq!(client.nonces.lock().unwrap().len(), 2, "one entry per peer");
    }

    #[tokio::test]
    async fn the_cache_starts_over_when_it_is_full() {
        let client = client().await;
        let ch = challenge(7, 0); // difficulty 0: every nonce verifies, so a solve is instant
        for i in 0..NONCES_KEPT {
            let mut token = [0u8; 32];
            token[..8].copy_from_slice(&(i as u64).to_le_bytes());
            client.forward_nonce(&ch, &token);
        }
        assert_eq!(
            client.nonces.lock().unwrap().len(),
            NONCES_KEPT,
            "every peer up to the limit is kept"
        );

        let mut extra = [0u8; 32];
        extra[..8].copy_from_slice(&(NONCES_KEPT as u64).to_le_bytes());
        client.forward_nonce(&ch, &extra);
        assert_eq!(
            client.nonces.lock().unwrap().len(),
            1,
            "a full cache is cleared before the next peer is kept"
        );
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use relayd::relay::Relay;

    /// The real relay on a loopback port, with an easy proof of work and no rate limit to speak of.
    async fn relay() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind the relay");
        let addr = socket.local_addr().expect("addr");
        let mut core = Relay::new(1, 90, 4096);
        core.set_rate_limit(30, 100_000);
        tokio::spawn(relayd::server::serve(
            Arc::new(socket),
            Arc::new(Mutex::new(core)),
        ));
        addr
    }

    /// A restarted node starts its registration sequence from the clock. Datagrams it forwarded before must not have
    /// pushed the old sequence past that, or the relay refuses the new node and keeps delivering to the dead one.
    #[tokio::test]
    async fn a_restarted_client_registers_after_one_that_forwarded_a_lot() {
        let addr = relay().await;
        let token = [5u8; 32];
        let before = RelayClient::bind(addr).await.expect("client");
        before.register(token).await.expect("first registration");
        for _ in 0..500 {
            before
                .send_forward([9u8; 32], b"data")
                .await
                .expect("forward");
        }
        // The renewal a live node sends every 30 s.
        before.send_register(token).await.expect("renewal");
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        drop(before);

        let after = RelayClient::bind(addr).await.expect("restarted client");
        after
            .register(token)
            .await
            .expect("the restarted client is admitted");
    }
}
