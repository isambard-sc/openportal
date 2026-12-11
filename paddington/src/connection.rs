// SPDX-FileCopyrightText: © 2024 Christopher Woods <Christopher.Woods@bristol.ac.uk>
// SPDX-License-Identifier: MIT

use anyhow::Context;
use anyhow::Error as AnyError;

use futures::{SinkExt, StreamExt};
use futures_channel::mpsc::{unbounded, UnboundedSender};
use futures_util::{future, pin_mut, stream::TryStreamExt};
use once_cell::sync::Lazy;
use secrecy::ExposeSecret;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fmt::Display;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::vec::Vec;
use tokio::net::TcpStream;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::RwLock as TokioRwLock;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::protocol::Message as TokioMessage;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::MaybeTlsStream;
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::server::{
    ErrorResponse as HandshakeErrorResponse, Request as HandshakeRequest,
    Response as HandshakeResponse,
};

use crate::anti_replay::{HandshakeNonceState, NoncedPayload, ReplayWindow};
use crate::command::Command;
use crate::config::{ClientConfig, PeerConfig, ServiceConfig};
use crate::crypto::{random_bytes, Key, Salt, SecretKey, KEY_SIZE};
use crate::error::Error;
use crate::exchange;
use crate::message::Message;

/// Largest WebSocket message (and frame) either side will accept.
///
/// Without an explicit `WebSocketConfig`, tungstenite defaults to a 16 MiB
/// frame and a 64 MiB message limit, and `read_frame` *reserves* the declared
/// payload length before any of it arrives - so ~14 attacker-controlled bytes
/// buy a 16 MiB allocation, pre-authentication, per connection. The largest
/// legitimate OpenPortal frame is a board `Sync` dump, which is orders of
/// magnitude below this; 2 MiB leaves generous headroom while bounding a
/// flood. Note the double-hex-plus-JSON envelope inflates a payload roughly
/// 4x on the wire, so this corresponds to a ~512 KiB plaintext message. See
/// `docs/specifications/security-review-2.md` (finding R22).
const MAX_WEBSOCKET_MESSAGE_SIZE: usize = 2 * 1024 * 1024;

/// How long a connection may remain unauthenticated before it is dropped.
///
/// The pre-authentication phase (WebSocket upgrade, first frame, peer
/// selection, `Handshake`, `PeerDetails`) previously had no deadline at all,
/// so a peer that completed the TCP handshake and then sent nothing held its
/// slot in the `MAX_UNAUTHENTICATED_CONNECTIONS` pool indefinitely - 2048 idle
/// sockets were enough to stop the listener accepting any new connection,
/// including from legitimate peers. Real handshakes complete in milliseconds;
/// 30 seconds is far above any plausible round-trip while still bounding a
/// slowloris. See `docs/specifications/security-review-2.md` (finding R21).
pub(crate) const HANDSHAKE_TIMEOUT_SECS: u64 = 30;

/// The `WebSocketConfig` used by both the client and the server, bounding
/// per-connection buffer growth (see `MAX_WEBSOCKET_MESSAGE_SIZE`).
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_SIZE))
        .max_write_buffer_size(MAX_WEBSOCKET_MESSAGE_SIZE)
}

/// Per-peer, process-lifetime nonce state for `Handshake`/`PeerDetails` -
/// unlike `ConnectionState`'s nonce fields, this must **not** reset per
/// connection, since it protects messages encrypted (at least partly)
/// under the permanent pre-shared key pair, which doesn't change across
/// reconnects. Keyed the same way `exchange.rs`'s connection registry
/// keys peers: `"{name}@{zone}"`. See
/// `docs/plans/replay-protection-design.md` §10.
static HANDSHAKE_NONCE_STATE: Lazy<TokioRwLock<HashMap<String, HandshakeNonceState>>> =
    Lazy::new(|| TokioRwLock::new(HashMap::new()));

fn handshake_peer_key(name: &str, zone: &str) -> String {
    format!("{}@{}", name, zone)
}

async fn take_handshake_nonce(name: &str, zone: &str) -> u64 {
    HANDSHAKE_NONCE_STATE
        .write()
        .await
        .entry(handshake_peer_key(name, zone))
        .or_default()
        .take_next_nonce()
}

async fn check_handshake_replay(
    name: &str,
    zone: &str,
    epoch: Option<u64>,
    nonce: Option<u64>,
) -> bool {
    HANDSHAKE_NONCE_STATE
        .write()
        .await
        .entry(handshake_peer_key(name, zone))
        .or_default()
        .check_replay(epoch, nonce)
}

#[derive(Debug, Clone, PartialEq)]
enum ConnectionStatus {
    None,
    Connecting,
    Connected,
    Disconnected,
    Error,
}

#[derive(Debug, Clone)]
struct ConnectionState {
    status: ConnectionStatus,
    last_activity: bradshaw::DateTime<bradshaw::Utc>,
    /// Nonce to assign to the *next* ongoing message this side sends -
    /// see `docs/plans/replay-protection-design.md`. Reset for free every
    /// time a fresh `ConnectionState` is created (i.e. every new physical
    /// connection), matching that a replayed message from a previous
    /// connection's traffic is meaningless once new session keys exist.
    next_nonce: u64,
    /// Tracks which nonces this side has already accepted from the peer,
    /// for detecting a replayed (or too-old) ongoing message.
    replay_window: ReplayWindow,
}

impl Default for ConnectionState {
    fn default() -> Self {
        ConnectionState {
            status: ConnectionStatus::None,
            last_activity: bradshaw::Utc::now(),
            next_nonce: 0,
            replay_window: ReplayWindow::new(),
        }
    }
}

impl ConnectionState {
    /// Returns the nonce to use for the next outgoing message, and
    /// advances the counter for the one after that.
    fn take_next_nonce(&mut self) -> u64 {
        let nonce = self.next_nonce;
        self.next_nonce += 1;
        nonce
    }

    /// Whether `nonce` should be accepted as a genuinely new message from
    /// the peer (`true`), or rejected as a replay / too old to tell
    /// (`false`) - see `docs/plans/replay-protection-design.md` §4.2. A
    /// payload with no nonce at all (`None` - a not-yet-upgraded peer) is
    /// always accepted; there is nothing to check it against, but if the peer
    /// *advertised* nonce support this is now logged - see finding R33.
    fn check_replay(&mut self, nonce: Option<u64>, peer_supports_nonce: bool, peer: &str) -> bool {
        self.replay_window
            .check_and_record_negotiated(nonce, peer_supports_nonce, peer)
    }

    fn set_error(&mut self) {
        self.status = ConnectionStatus::Error;
        self.last_activity = bradshaw::Utc::now();
    }

    fn set_disconnected(&mut self) {
        self.status = ConnectionStatus::Disconnected;
        self.last_activity = bradshaw::Utc::now();
    }

    fn set_connecting(&mut self) -> Result<(), Error> {
        if self.status == ConnectionStatus::None {
            self.status = ConnectionStatus::Connecting;
            self.last_activity = bradshaw::Utc::now();
            Ok(())
        } else {
            Err(Error::BusyLine(format!(
                "Connection is already {:?}",
                self.status
            )))
        }
    }

    fn set_connected(&mut self) -> Result<(), Error> {
        if self.status == ConnectionStatus::Connecting {
            self.status = ConnectionStatus::Connected;
            self.last_activity = bradshaw::Utc::now();
            Ok(())
        } else {
            Err(Error::BusyLine(format!(
                "Connection is not connecting - it is {:?}",
                self.status
            )))
        }
    }

    fn register_activity(&mut self) {
        self.last_activity = bradshaw::Utc::now();
    }
}

/// Log which TLS key exchange a `wss://` connection negotiated, so an operator
/// can see whether it is post-quantum (`X25519MLKEM768`) - which depends on the
/// proxy that terminates TLS in front of the peer. A plain `ws://` connection
/// has no TLS to report.
fn log_tls_key_exchange(url: &impl std::fmt::Display, stream: &MaybeTlsStream<TcpStream>) {
    if let MaybeTlsStream::Rustls(tls) = stream {
        let (_, connection) = tls.get_ref();

        tracing::info!(
            "TLS to {}: {:?} with {} key exchange",
            url,
            connection.protocol_version(),
            connection
                .negotiated_key_exchange_group()
                .map(|group| format!("{:?}", group.name()))
                .unwrap_or_else(|| "an unknown".to_owned())
        );
    }
}

#[derive(Debug, Clone)]
pub struct Connection {
    state: Arc<StdMutex<ConnectionState>>,
    config: ServiceConfig,
    inner_key: Option<SecretKey>,
    outer_key: Option<SecretKey>,
    inner_key_salt: Option<Salt>,
    outer_key_salt: Option<Salt>,
    peer: Option<PeerConfig>,
    tx: Option<Arc<TokioMutex<UnboundedSender<TokioMessage>>>>,
    /// Whether the peer on the other end confirmed (via `PeerDetails`,
    /// exchanged once during the handshake) that it understands
    /// `NoncedPayload` for ongoing traffic. Set once, alongside
    /// `inner_key`/`outer_key`, and never changed again for the lifetime
    /// of this connection - a plain field rather than something behind
    /// `state`'s mutex, since (unlike the nonce counter/window) it never
    /// mutates per-message. Gates whether `send_message` wraps its
    /// outgoing payload with a nonce at all: sending the new shape to a
    /// peer that never confirmed support for it would break that peer
    /// outright, not degrade gracefully - see
    /// `docs/plans/replay-protection-design.md` §9.
    peer_supports_nonce: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StandbyStatus {
    server_is_secondary: bool,
    client_is_secondary: bool,
}

impl Display for StandbyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.server_is_secondary() {
            write!(f, "Server is secondary")
        } else if self.client_is_secondary() {
            write!(f, "Client is secondary")
        } else {
            write!(f, "Primary")
        }
    }
}

impl StandbyStatus {
    pub fn primary() -> Self {
        StandbyStatus {
            server_is_secondary: false,
            client_is_secondary: false,
        }
    }

    pub fn secondary_server() -> Self {
        StandbyStatus {
            server_is_secondary: true,
            client_is_secondary: false,
        }
    }

    pub fn secondary_client() -> Self {
        StandbyStatus {
            server_is_secondary: false,
            client_is_secondary: true,
        }
    }

    pub fn is_primary(&self) -> bool {
        !self.server_is_secondary && !self.client_is_secondary
    }

    pub fn server_is_secondary(&self) -> bool {
        self.server_is_secondary
    }

    pub fn client_is_secondary(&self) -> bool {
        self.client_is_secondary
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PeerDetails {
    name: String,
    zone: String,
    version: u32,
    standby_status: StandbyStatus,
    /// Whether the sender of *this* `PeerDetails` understands
    /// `NoncedPayload` for ongoing traffic - see
    /// `docs/plans/replay-protection-design.md` §9 and
    /// `docs/specifications/security-model.md` §9. `#[serde(default)]` so
    /// a pre-upgrade peer (whose `PeerDetails` simply has no such field)
    /// deserialises as `false`, which is the correct answer for it: it
    /// genuinely doesn't support this yet.
    #[serde(default)]
    supports_nonce: bool,
    /// Replay-protection nonce for this `PeerDetails` message - see
    /// `Handshake::nonce` and `docs/plans/replay-protection-design.md`
    /// §10. Same `#[serde(default)]` backward-compatibility reasoning.
    #[serde(default)]
    nonce: Option<u64>,
    /// Sending process incarnation - see `Handshake::epoch`.
    #[serde(default)]
    epoch: Option<u64>,
}

impl Display for PeerDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}) - {}", self.name, self.zone, self.standby_status)
    }
}

impl PeerDetails {
    fn new(name: &str, zone: &str, status: &StandbyStatus, nonce: u64) -> Self {
        // everything is currently version 2
        PeerDetails {
            name: name.to_string(),
            zone: zone.to_string(),
            version: 2,
            standby_status: status.clone(),
            supports_nonce: true,
            nonce: Some(nonce),
            epoch: Some(crate::anti_replay::process_epoch()),
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn zone(&self) -> &str {
        &self.zone
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn status(&self) -> &StandbyStatus {
        &self.standby_status
    }

    fn supports_nonce(&self) -> bool {
        self.supports_nonce
    }

    fn nonce(&self) -> Option<u64> {
        self.nonce
    }

    fn epoch(&self) -> Option<u64> {
        self.epoch
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckStandby {}

impl CheckStandby {
    fn new() -> Self {
        CheckStandby {}
    }
}

pub(crate) fn envelope_message<T>(
    message: T,
    inner_key: &SecretKey,
    outer_key: &SecretKey,
    inner_key_salt: &Salt,
    outer_key_salt: &Salt,
) -> Result<TokioMessage, AnyError>
where
    T: Serialize,
{
    // we will now generate per-message keys, using a
    // random additional info and the salts for this connection
    let inner_info = random_bytes(KEY_SIZE)?;
    let outer_info = random_bytes(KEY_SIZE)?;

    let inner_key = inner_key
        .expose_secret()
        .derive(inner_key_salt, Some(&inner_info))?;
    let outer_key = outer_key
        .expose_secret()
        .derive(outer_key_salt, Some(&outer_info))?;

    Ok(TokioMessage::text(
        hex::encode(&inner_info)
            + &hex::encode(&outer_info)
            + &outer_key
                .expose_secret()
                .encrypt(inner_key.expose_secret().encrypt(message)?)?,
    ))
}

pub(crate) fn deenvelope_message<T>(
    message: TokioMessage,
    inner_key: &SecretKey,
    outer_key: &SecretKey,
    inner_key_salt: &Salt,
    outer_key_salt: &Salt,
) -> Result<T, AnyError>
where
    T: DeserializeOwned,
{
    let message = message.to_text()?;

    if message.len() < 4 * KEY_SIZE + 2 {
        tracing::warn!("Message too short to de-envelop: {}", message.len());
        return Err(Error::Incompatible("Message too short to de-envelop".to_string()).into());
    }

    // Slice with `str::get` rather than `&message[..]`: the byte offsets
    // below (64, 128) land mid-way through a multi-byte UTF-8 character if an
    // attacker crafts a text frame with one straddling those positions, and
    // direct `str` byte-indexing panics on a non-char-boundary. `get` returns
    // `None` instead, which we turn into a clean de-envelope error. A
    // legitimate frame is always pure ASCII hex, so this never rejects real
    // traffic.
    let too_short = || Error::Incompatible("Message too short to de-envelop".to_string());

    // the hex-encoded string is 2 times the number of bytes
    let inner_info = hex::decode(message.get(0..(2 * KEY_SIZE)).ok_or_else(too_short)?)?;
    let outer_info = hex::decode(
        message
            .get((2 * KEY_SIZE)..(4 * KEY_SIZE))
            .ok_or_else(too_short)?,
    )?;
    let ciphertext = message.get((4 * KEY_SIZE)..).ok_or_else(too_short)?;

    let inner_key = inner_key
        .expose_secret()
        .derive(inner_key_salt, Some(&inner_info))?;

    let outer_key = outer_key
        .expose_secret()
        .derive(outer_key_salt, Some(&outer_info))?;

    Ok(inner_key
        .expose_secret()
        .decrypt::<T>(&outer_key.expose_secret().decrypt::<String>(ciphertext)?)?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Handshake {
    session_key: SecretKey,
    engine: String,
    version: String,
    /// Replay-protection nonce for this handshake message, checked against
    /// a per-peer window that (unlike ongoing traffic's) persists across
    /// reconnects - see `docs/plans/replay-protection-design.md` §10.
    /// `#[serde(default)]` so a pre-upgrade peer's `Handshake` (which
    /// predates this field) deserialises as `None`, meaning "nothing to
    /// check, accept unconditionally" - safe, since serde already ignores
    /// unknown fields, so this side sending a nonce to an old peer never
    /// breaks it either.
    #[serde(default)]
    nonce: Option<u64>,
    /// Identifies the *sending process incarnation*, so the receiver can tell
    /// a restart (whose in-memory nonce counter legitimately restarted at
    /// zero) from a replay of an old message. The receiver keeps one replay
    /// window per epoch - see `anti_replay::HandshakeNonceState` and
    /// `docs/specifications/security-review-2.md` (finding R10). Rides inside
    /// the AEAD like the nonce, so it cannot be forged or stripped by an
    /// on-path attacker. `#[serde(default)]` for the same
    /// backward-compatibility reason as `nonce`: a pre-epoch peer's message
    /// deserialises as `None`, which gets its own window and so behaves
    /// exactly as it did before.
    #[serde(default)]
    epoch: Option<u64>,
}

impl Connection {
    pub fn new(config: ServiceConfig) -> Self {
        Connection {
            state: Arc::new(StdMutex::new(ConnectionState::default())),
            config,
            inner_key: None,
            outer_key: None,
            inner_key_salt: None,
            outer_key_salt: None,
            peer: None,
            tx: None,
            peer_supports_nonce: false,
        }
    }

    ///
    /// Return the name of the connection - this is the name of the peer
    /// that the connection is connected to.
    ///
    pub fn name(&self) -> String {
        self.peer.as_ref().unwrap_or(&PeerConfig::None).name()
    }

    ///
    /// Return the zone of the connection - both sides of the connection
    /// must agree on the same zone
    ///
    pub fn zone(&self) -> String {
        self.peer.as_ref().unwrap_or(&PeerConfig::None).zone()
    }

    ///
    /// Close the connection
    ///
    pub async fn disconnect(&mut self) -> Result<(), Error> {
        if let Some(tx) = self.tx.as_ref() {
            tracing::warn!(
                "Disconnecting connection to peer: {}@{}",
                self.name(),
                self.zone()
            );
            let mut tx = tx.lock().await;
            tx.close()
                .await
                .with_context(|| "Error closing connection")?;
        }

        Ok(())
    }

    ///
    /// Watchdog check the connection is still active
    ///
    pub async fn watchdog(&mut self) -> Result<(), Error> {
        let last_activity = match self.state.lock() {
            Ok(state) => state.last_activity,
            Err(e) => {
                tracing::warn!("Error getting last activity: {:?}", e);
                // return ok as we will check again
                return Ok(());
            }
        };

        if last_activity < bradshaw::Utc::now() - bradshaw::Duration::seconds(300) {
            tracing::warn!(
                "*WATCHDOG* Connection to peer: {}@{} has not been active for over 300 seconds - disconnecting",
                self.name(),
                self.zone()
            );

            match self.disconnect().await {
                Ok(_) => (),
                Err(e) => {
                    // only log this, as we are already in a watchdog
                    tracing::warn!("Error disconnecting connection: {:?}", e);
                }
            }
        }

        Ok(())
    }

    ///
    /// Send a message to the peer on the other end of the connection.
    ///
    pub async fn send_message(&self, message: &str) -> Result<(), Error> {
        if message.is_empty() {
            tracing::warn!("Empty message - not sending");
            return Ok(());
        }

        let tx = self.tx.as_ref().ok_or_else(|| {
            tracing::warn!("No connection to send message to!");
            Error::InvalidPeer("No connection to send message to!".to_string())
        })?;

        let mut tx = tx.lock().await;

        let inner_key = self.inner_key.as_ref().ok_or_else(|| {
            tracing::warn!("No inner key to send message with!");
            Error::InvalidPeer("No inner key to send message with!".to_string())
        })?;

        let outer_key = self.outer_key.as_ref().ok_or_else(|| {
            tracing::warn!("No outer key to send message with!");
            Error::InvalidPeer("No outer key to send message with!".to_string())
        })?;

        let inner_key_salt = self.inner_key_salt.as_ref().ok_or_else(|| {
            tracing::warn!("No inner key salt to send message with!");
            Error::InvalidPeer("No inner key salt to send message with!".to_string())
        })?;

        let outer_key_salt = self.outer_key_salt.as_ref().ok_or_else(|| {
            tracing::warn!("No outer key salt to send message with!");
            Error::InvalidPeer("No outer key salt to send message with!".to_string())
        })?;

        let nonce = match self.state.lock() {
            Ok(mut state) => state.take_next_nonce(),
            Err(e) => {
                return Err(Error::Poison(format!(
                    "Error getting connection state lock to assign a nonce: {}",
                    e
                )));
            }
        };

        let payload = NoncedPayload::for_peer(nonce, message.to_string(), self.peer_supports_nonce);

        tx.send(envelope_message(
            payload,
            inner_key,
            outer_key,
            inner_key_salt,
            outer_key_salt,
        )?)
        .await
        .with_context(|| "Error sending message to peer")?;

        Ok(())
    }

    ///
    /// This function should be called by the handler of errors raised
    /// by the make_connection or handle_connection functions, when
    /// an error is detected. This sets the state of the connection
    /// to error (it will have been automatically closed)
    ///
    pub async fn set_error(&mut self) {
        self.closed_connection().await;

        match self.state.lock() {
            Ok(mut state) => {
                state.set_error();
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to error: {:?}", e);
            }
        }

        self.tx = None;
        self.inner_key = None;
        self.outer_key = None;
        self.peer = None;
    }

    ///
    /// Internal function called to indicate that the connection has
    /// been correctly closed.
    ///
    async fn closed_connection(&mut self) {
        exchange::unregister(self)
            .await
            .with_context(|| {
                "Error unregistering connection with exchange. Ensure the connection is open."
            })
            .unwrap_or_else(|e| {
                tracing::error!("Error unregistering connection with exchange: {:?}", e);
            });

        match self.state.lock() {
            Ok(mut state) => {
                state.set_disconnected();
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to disconnected: {:?}", e);
            }
        }
        self.tx = None;
        self.inner_key = None;
        self.outer_key = None;
        self.peer = None;
    }

    ///
    /// Call this function to initiate a client connection to the passed
    /// peer. This will initiate the connection and then enter an event
    /// loop to handle the sending and receiving of messages.
    ///
    pub async fn make_connection(&mut self, peer: &PeerConfig) -> Result<(), Error> {
        // first, check that the peer is a server
        let server = match peer {
            PeerConfig::Server(server) => server,
            _ => {
                tracing::warn!("Peer '{}' must be a server to make a connection.", peer);
                return Err(Error::InvalidPeer(
                    "Peer must be a server to make a connection.".to_string(),
                ));
            }
        };

        // now check that we aren't already handling a connection
        match self.state.lock() {
            Ok(mut state) => {
                state.set_connecting()?;
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to connecting: {:?}", e);
                return Err(Error::BusyLine(
                    "Error setting connection state to connecting.".to_string(),
                ));
            }
        }

        // we now know we are the only ones handling a connection,
        // so it is safe to update the peer and keys

        // save the peer we are connecting to
        self.peer = Some(peer.clone());
        let peer_name = peer.name();
        let peer_zone = peer.zone();

        // create two salts for the connection
        let inner_key_salt = Salt::generate()?;
        let outer_key_salt = Salt::generate()?;

        let url = server.get_websocket_url()?.to_string();

        tracing::info!("Connecting to WebSocket at: {} - initiating handshake", url);

        // Send the HKDF salts in the clear. HKDF salts are public by design, so
        // there is no need to hide them - and message security does not rely on
        // salt secrecy (a fresh random per-message `info` is mixed into every
        // derivation regardless, see §3.3). We advertise this "plain" format
        // with an explicit header; a server reading it knows not to un-XOR (an
        // old server, lacking this negotiation, would instead un-XOR and fail,
        // so upgrade listening/server sides before initiating/client sides). See
        // docs/specifications/security-review.md (finding F15).
        let mut request = url
            .clone()
            .into_client_request()
            .with_context(|| format!("Error creating client request for WebSocket at: {}", url))?;

        request.headers_mut().insert(
            "openportal-salt-format",
            "plain"
                .parse()
                .with_context(|| format!("Error setting salt format for WebSocket at: {}", url))?,
        );

        request.headers_mut().insert(
            "openportal-inner-salt",
            inner_key_salt.to_string().parse().with_context(|| {
                format!("Error parsing inner key salt for WebSocket at: {}", url)
            })?,
        );

        request.headers_mut().insert(
            "openportal-outer-salt",
            outer_key_salt.to_string().parse().with_context(|| {
                format!("Error parsing outer key salt for WebSocket at: {}", url)
            })?,
        );

        let socket = match connect_async_with_config(request, Some(websocket_config()), false).await
        {
            Ok((socket, _)) => socket,
            Err(e) => {
                tracing::warn!("Error connecting to WebSocket at: {} - {:?}", url, e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        };

        log_tls_key_exchange(&url, socket.get_ref());

        // Split the WebSocket stream into incoming and outgoing parts
        let (mut outgoing, mut incoming) = socket.split();

        // the client generates a handshake that contains the new session outer key,
        // the name of its comms engine and version, and sends this to the server
        // using the pre-shared client/server inner and outer keys
        let outer_key = Key::generate();
        let handshake_nonce = take_handshake_nonce(&peer_name, &peer_zone).await;

        let handshake = Handshake {
            session_key: outer_key.clone(),
            engine: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            nonce: Some(handshake_nonce),
            epoch: Some(crate::anti_replay::process_epoch()),
        };

        let message = match envelope_message(
            handshake,
            &server.inner_key(),
            &server.outer_key(),
            &inner_key_salt,
            &outer_key_salt,
        ) {
            Ok(message) => message,
            Err(e) => {
                tracing::warn!("Error enveloping message: {:?}", e);
                self.set_error().await;
                return Err(e.into());
            }
        };

        if let Err(r) = outgoing.send(message).await {
            self.set_error().await;
            return Err(Error::Any(r.into()));
        }

        // receive the response
        let response = match incoming.next().await {
            Some(response) => response,
            None => {
                tracing::warn!("Error receiving response from peer. Ensure the peer is valid and the connection is open.");
                self.set_error().await;
                return Err(Error::InvalidPeer(
                    "Error receiving response from peer. Ensure the peer is valid and the connection is open.".to_string(),
                ));
            }
        };

        let response = match response {
            Ok(response) => response,
            Err(e) => {
                tracing::warn!("Error receiving response from peer: {:?}", e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        };

        // the server has generated a new session inner key, and has put this into
        // a handshake with its comms engine and version, and sent that
        // wrapped using the client/server inner key and the new session outer key
        let handshake: Handshake = match deenvelope_message(
            response,
            &server.inner_key(),
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        ) {
            Ok(inner_key) => inner_key,
            Err(e) => {
                tracing::warn!("Error de-enveloping message: {:?}", e);
                self.set_error().await;
                return Err(e.into());
            }
        };

        if !check_handshake_replay(&peer_name, &peer_zone, handshake.epoch, handshake.nonce).await {
            tracing::warn!(
                "Rejected replayed (or too-old) Handshake response from {}@{} (nonce {:?})",
                peer_name,
                peer_zone,
                handshake.nonce
            );
            self.set_error().await;
            return Err(Error::InvalidPeer(
                "Rejected replayed Handshake response - closing connection.".to_string(),
            ));
        }

        let inner_key = handshake.session_key.clone();

        // Reject a null (all-zero) session key from the peer (finding F15).
        // Only the peer could send this, and it would weaken the session, so
        // refuse rather than proceed with a degenerate key.
        if inner_key.expose_secret().is_null() {
            tracing::warn!("Rejected null session key from server - closing connection.");
            return Err(Error::InvalidPeer(
                "Peer sent a null session key - closing connection.".to_string(),
            ));
        }

        // the final step is for the client to send the server its PeerDetails,
        // and for the server to respond. These should match up with
        // what we expect
        let peer_details_nonce = take_handshake_nonce(&peer_name, &peer_zone).await;
        let peer_details = PeerDetails::new(
            &self.config.name(),
            &peer_zone,
            &StandbyStatus::primary(),
            peer_details_nonce,
        );

        let message = match envelope_message(
            peer_details,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        ) {
            Ok(message) => message,
            Err(e) => {
                tracing::warn!("Error enveloping message: {:?}", e);
                self.set_error().await;
                return Err(e.into());
            }
        };

        if let Err(r) = outgoing.send(message).await {
            self.set_error().await;
            return Err(Error::Any(r.into()));
        }

        // receive the response
        let response = match incoming.next().await {
            Some(response) => response,
            None => {
                tracing::warn!("Error receiving response from peer. Ensure the peer is valid and the connection is open.");
                self.set_error().await;
                return Err(Error::InvalidPeer(
                    "Error receiving response from peer. Ensure the peer is valid and the connection is open.".to_string(),
                ));
            }
        };

        let response = match response {
            Ok(response) => response,
            Err(e) => {
                tracing::warn!("Error receiving response from peer: {:?}", e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        };

        // the response should be the server's peer details, which should match what we expect
        let peer_details: PeerDetails = match deenvelope_message(
            response,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        ) {
            Ok(peer_details) => peer_details,
            Err(e) => {
                tracing::warn!("Error de-enveloping message: {:?}", e);
                self.set_error().await;
                return Err(e.into());
            }
        };

        if !check_handshake_replay(
            &peer_name,
            &peer_zone,
            peer_details.epoch(),
            peer_details.nonce(),
        )
        .await
        {
            tracing::warn!(
                "Rejected replayed (or too-old) PeerDetails from {}@{} (nonce {:?})",
                peer_name,
                peer_zone,
                peer_details.nonce()
            );
            self.set_error().await;
            return Err(Error::InvalidPeer(
                "Rejected replayed PeerDetails - closing connection.".to_string(),
            ));
        }

        tracing::info!(
            "Connecting to peer {}, comms engine {} version {}",
            peer_details,
            handshake.engine,
            handshake.version
        );

        // eventually we could check the engine and version here,
        // and do different things based on compatibility, but not for now

        if peer_details.name() != peer_name {
            tracing::warn!(
                "Peer name does not match expected name: {} != {}",
                peer_details.name(),
                peer_name
            );
            self.set_error().await;
            return Err(Error::InvalidPeer(
                "Peer name does not match expected name.".to_string(),
            ));
        }

        if peer_details.zone() != peer_zone {
            tracing::warn!(
                "Peer zone does not match expected zone: {} != {}",
                peer_details.zone(),
                peer_zone,
            );
            self.set_error().await;
            return Err(Error::InvalidPeer(
                "Peer zone does not match expected zone.".to_string(),
            ));
        }

        if peer_details.version() != 2 {
            tracing::warn!(
                "Peer version does not match expected version: {} != 2",
                peer_details.version()
            );
            self.set_error().await;
            return Err(Error::InvalidPeer(
                "Peer version does not match expected version.".to_string(),
            ));
        }

        // check to see if this is a primary or standby (secondary) connection
        let standby = peer_details.status();

        if !standby.is_primary() {
            tracing::info!(
                "Connection to {}@{} is not primary: {}",
                peer_name,
                peer_zone,
                standby
            );

            // get a RAII object to increment the number of secondary
            // connections for this peer
            let waiter =
                exchange::get_standby_waiter(peer_details.name(), peer_details.zone()).await?;

            if standby.server_is_secondary() {
                tracing::warn!("Server is a secondary connection - not allowed");
                self.set_error().await;
                return Err(Error::ServerIsSecondary(
                    "Server is a secondary connection - not allowed".to_string(),
                ));
            }

            let mut client_is_secondary = standby.client_is_secondary();

            while client_is_secondary {
                // wait 1 second and then ask the server to check again
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                tracing::debug!("Asking server to check standby status");

                let message = envelope_message(
                    CheckStandby::new(),
                    &inner_key,
                    &outer_key,
                    &inner_key_salt,
                    &outer_key_salt,
                )?;

                if let Err(r) = outgoing.send(message).await {
                    self.set_error().await;
                    return Err(Error::Any(r.into()));
                }

                // wait for the response
                let message = incoming.next().await.ok_or_else(|| {
                    tracing::warn!("No standby response received - closing connection");
                    Error::InvalidPeer(
                        "No standby response received - closing connection.".to_string(),
                    )
                })??;

                let standby = deenvelope_message::<StandbyStatus>(
                    message,
                    &inner_key,
                    &outer_key,
                    &inner_key_salt,
                    &outer_key_salt,
                )
                .with_context(|| "Error de-enveloping standby response - closing connection")?;

                tracing::debug!("Standby status: {}", standby);

                if standby.is_primary() {
                    tracing::info!(
                        "Connection for {}@{} is now primary - continuing",
                        peer_name,
                        peer_zone
                    );

                    client_is_secondary = false;
                } else if standby.server_is_secondary() {
                    tracing::warn!(
                        "Server for {}@{} is a secondary connection - not allowed",
                        peer_name,
                        peer_zone
                    );
                    self.set_error().await;
                    return Err(Error::ServerIsSecondary(
                        "Server is a secondary connection - not allowed".to_string(),
                    ));
                }
            }

            // make sure we've dropped the waiter (should be automatic)
            drop(waiter);
        }

        tracing::info!("Handshake complete!");

        // we can now save these keys as the new session keys for the connection
        self.inner_key = Some(inner_key.clone());
        self.outer_key = Some(outer_key.clone());
        self.inner_key_salt = Some(inner_key_salt.clone());
        self.outer_key_salt = Some(outer_key_salt.clone());
        self.peer_supports_nonce = peer_details.supports_nonce();

        // finally, we need to create a new channel for sending messages
        let (tx, rx) = unbounded::<TokioMessage>();

        // save this with the connection
        self.tx = Some(Arc::new(TokioMutex::new(tx)));

        // and we can register this connection - need to unregister when disconnected
        match exchange::register(self.clone()).await {
            Ok(_) => (),
            Err(e) => {
                tracing::warn!("Error registering connection with exchange: {:?}", e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        };

        // we have now connected :-)
        match self.state.lock() {
            Ok(mut state) => {
                state.set_connected()?;
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to connected: {:?}", e);
                return Err(Error::BusyLine(
                    "Error setting connection state to connected.".to_string(),
                ));
            }
        }

        // and now we can start the message handling loop - make sure to
        // handle the sending of messages to others
        let received_from_peer = incoming.try_for_each(|msg| {
            if msg.is_empty() {
                // this may happen, e.g. if the connection is closed
                // This can be safely ignored
                return future::ok(());
            }

            // we need to deenvelope the message
            let wrapped: NoncedPayload = match deenvelope_message(
                msg,
                &inner_key,
                &outer_key,
                &inner_key_salt,
                &outer_key_salt,
            ) {
                Ok(wrapped) => wrapped,
                Err(e) => {
                    tracing::warn!("Error de-enveloping message: {:?}", e);
                    return future::ok(());
                }
            };

            let (nonce, msg) = wrapped.into_parts();

            // check for replay and record the last time we successfully
            // received a message in the same lock scope - see
            // docs/plans/replay-protection-design.md. Fail closed (treat
            // as a replay) if the state lock itself is unavailable, since
            // we can no longer verify the message wasn't already seen.
            let accepted = match self.state.lock() {
                Ok(mut state) => {
                    let accepted = state.check_replay(nonce, self.peer_supports_nonce, &peer_name);
                    state.register_activity();
                    accepted
                }
                Err(e) => {
                    tracing::warn!(
                        "Error getting connection state lock to check for replay - \
                         dropping message: {}",
                        e
                    );
                    false
                }
            };

            if !accepted {
                tracing::warn!(
                    "Rejected replayed (or too-old) message from {}@{} (nonce {:?})",
                    peer_name,
                    peer_zone,
                    nonce
                );
                return future::ok(());
            }

            exchange::received(Message::received_from(&peer_name, &peer_zone, &msg))
                .unwrap_or_else(|e| {
                    tracing::warn!("Error handling message: {:?}", e);
                });

            future::ok(())
        });

        // handle messages that should be sent to the client (received locally
        // from other services that should be forwarded to the client via the
        // outgoing stream)
        let send_to_peer = rx.map(Ok).forward(outgoing);

        // now tell ourselves who has connected
        match exchange::received(
            Command::connected(
                &peer_name,
                &peer_zone,
                &handshake.engine,
                &handshake.version,
            )
            .into(),
        ) {
            Ok(_) => (),
            Err(e) => {
                tracing::warn!("Error triggering /connected control message: {:?}", e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        }

        // now tell ourselves that we have received a watchdog message
        // from this peer - this will start a periodic watchdog check
        exchange::received(Command::watchdog(&peer_name, &peer_zone).into())
            .with_context(|| "Error triggering /watchdog control message")?;

        // finally, send a keepalive message to the peer - this will start
        // a ping-pong with the peer that should keep it open
        // (client sends, as the server should already be set up now)
        match exchange::send(Message::keepalive(&peer_name, &peer_zone)).await {
            Ok(_) => (),
            Err(e) => {
                tracing::warn!("Error sending keepalive message: {:?}", e);
                self.set_error().await;
                return Err(Error::Any(e.into()));
            }
        }

        pin_mut!(received_from_peer, send_to_peer);
        future::select(received_from_peer, send_to_peer).await;

        // we've exited, meaning that this connection is now closed
        self.closed_connection().await;

        Ok(())
    }

    ///
    /// Call this function to handle a new connection made from a client.
    /// This function will handle the handshake and then enter an event
    /// loop to handle the sending and receiving of messages.
    ///
    #[allow(clippy::result_large_err)]
    pub async fn handle_connection(
        &mut self,
        stream: TcpStream,
        permit: OwnedSemaphorePermit,
        authenticated: tokio::sync::oneshot::Sender<()>,
    ) -> Result<(), Error> {
        // Hold the unauthenticated-connection slot (finding F11) until this peer
        // authenticates. Kept in an `Option` so it can be released explicitly
        // at that point; if the handshake fails first, it is released when this
        // function returns and `permit` is dropped.
        let mut permit = Some(permit);

        // Signals the caller's handshake watchdog (finding R21) that this
        // connection authenticated in time. Dropped without sending if the
        // handshake fails, which the watchdog also treats as "stop watching".
        let mut authenticated = Some(authenticated);

        // Reject new connections during soft restart
        if crate::exchange::is_soft_restart_in_progress() {
            tracing::warn!("Rejecting new connection - soft restart in progress");
            return Err(Error::Unavailable(
                "Agent is performing a soft restart - please retry".to_string(),
            ));
        }

        let service_name = self.config.name();

        if service_name.is_empty() {
            tracing::warn!("Service must have a name to handle a connection.");
            return Err(Error::InvalidPeer(
                "Service must have a name to handle a connection.".to_string(),
            ));
        }

        // check we aren't handling another connection
        match self.state.lock() {
            Ok(mut state) => {
                state.set_connecting()?;
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to connecting: {:?}", e);
                return Err(Error::BusyLine(
                    "Error setting connection state to connecting.".to_string(),
                ));
            }
        }

        // we now know we are the only ones handling the connection,
        // and are safe to update the keys etc.

        let mut client_ip: std::net::IpAddr = stream
            .peer_addr()
            .with_context(|| "Error getting the peer address. Ensure the connection is open.")?
            .ip();

        let proxy_header = self.config.proxy_header();
        let mut proxy_client = None;

        let mut inner_key_salt: String = String::new();
        let mut outer_key_salt: String = String::new();

        // Whether the client sent its salts in the clear (new format) or
        // XOR-masked with the pre-shared keys (legacy). The client advertises
        // the plain format with the `openportal-salt-format: plain` header; an
        // old client omits it, so we default to the legacy un-masking. The
        // client initiates and cannot negotiate before this first message, so
        // it commits to one encoding - detecting it here per-connection is what
        // lets an upgraded server keep talking to not-yet-upgraded clients. See
        // docs/specifications/security-review.md (finding F15).
        let mut client_salt_is_plain = false;

        let process_headers = |request: &HandshakeRequest,
                               response: HandshakeResponse|
         -> Result<HandshakeResponse, HandshakeErrorResponse> {
            if let Some(proxy_header) = proxy_header {
                if let Some(value) = request
                    .headers()
                    .get(proxy_header)
                    .and_then(|value| value.to_str().ok())
                {
                    proxy_client = Some(value.to_string());
                }
            }

            client_salt_is_plain = request
                .headers()
                .get("openportal-salt-format")
                .and_then(|value| value.to_str().ok())
                .map(|value| value.eq_ignore_ascii_case("plain"))
                .unwrap_or(false);

            inner_key_salt = request
                .headers()
                .get("openportal-inner-salt")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();

            outer_key_salt = request
                .headers()
                .get("openportal-outer-salt")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();

            Ok(response)
        };

        let ws_stream = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            process_headers,
            Some(websocket_config()),
        )
        .await
        .with_context(|| {
            format!(
                "Error accepting WebSocket connection from: {}. Closing connection.",
                client_ip
            )
        })?;

        // `Salt::from_str` requires exactly `SALT_SIZE` bytes. An **absent** header
        // reaches here as `""` via the `unwrap_or_default()` above, which used to
        // decode to an empty salt and connect anyway - orion's HMAC accepts an empty
        // key, so the per-connection salt defence silently vanished with no error and
        // no log. Distinguish missing from malformed so the operator can tell which.
        // See docs/specifications/security-review-2.md (finding R33).
        //
        // Note the legacy XOR-masked salt format is unaffected: un-masking happens
        // further down, on an already-parsed salt, and both operands are now
        // guaranteed to be `SALT_SIZE` (`Salt::xor` zips, so a short salt used to
        // silently shorten the result too).
        let parse_salt = |value: &str, which: &str| -> Result<Salt, Error> {
            if value.is_empty() {
                return Err(Error::InvalidPeer(format!(
                    "Connection from {} sent no `openportal-{}-salt` header. Every \
                     client must supply both handshake salts.",
                    client_ip, which
                )));
            }

            value
                .parse::<Salt>()
                .with_context(|| {
                    format!(
                        "Connection from {} sent an invalid `openportal-{}-salt` header",
                        client_ip, which
                    )
                })
                .map_err(Error::Any)
        };

        let inner_key_salt: Salt = parse_salt(&inner_key_salt, "inner")?;
        let outer_key_salt: Salt = parse_salt(&outer_key_salt, "outer")?;

        // `client_ip` is currently the real TCP peer address. A proxy-supplied
        // client address (from `proxy_header`) is only honoured when that peer
        // is a configured trusted proxy; otherwise the header is ignored and
        // the real peer address is kept. This closes the X-Forwarded-For-style
        // spoofing of the IP allow-list described in
        // docs/specifications/security-review.md (finding F6). Fails closed: if
        // `proxy_header` is set but no `trusted_proxy` is configured, forwarded
        // addresses are never trusted.
        if let Some(proxy_client) = proxy_client {
            let peer_ip = client_ip;
            match self.config.trusted_proxy() {
                Some(trusted) if trusted.matches(&peer_ip) => {
                    let forwarded: std::net::IpAddr = proxy_client
                        .parse()
                        .with_context(|| "Error parsing proxy client address")?;
                    tracing::info!(
                        "Trusted proxy {} supplied client address {}",
                        peer_ip,
                        forwarded
                    );
                    client_ip = forwarded;
                }
                Some(_) => {
                    tracing::warn!(
                        "Ignoring proxy header from {}: it is not a configured trusted proxy. \
                         Set `trusted_proxy` to the proxy's address/range to honour it.",
                        peer_ip
                    );
                }
                None => {
                    tracing::warn!(
                        "Ignoring proxy header from {}: `proxy_header` is set but no \
                         `trusted_proxy` is configured, so a forwarded client address cannot \
                         be trusted. Set `trusted_proxy` to the proxy's address/range.",
                        peer_ip
                    );
                }
            }
        }

        // this doesn't need to be mutable any more
        let client_ip = client_ip;

        tracing::info!("Accepted connection from peer: {}", client_ip);

        let clients: Vec<ClientConfig> = self
            .config
            .clients()
            .iter()
            .filter(|client| client.matches(client_ip))
            .cloned()
            .collect();

        if clients.is_empty() {
            tracing::warn!("No matching peer found for address: {}", client_ip);
            return Err(Error::InvalidPeer(
                "No matching peer found for address.".to_string(),
            ));
        }

        // Split the WebSocket stream into incoming and outgoing parts
        let (mut outgoing, mut incoming) = ws_stream.split();

        // do the handshake with the client - the client should have sent an initial message
        // with the peer information
        let message = incoming
            .next()
            .await
            .ok_or_else(|| {
                tracing::warn!("No peer information received - closing connection.");
                Error::InvalidPeer("No peer information received - closing connection.".to_string())
            })?
            .unwrap_or_else(|_| TokioMessage::text(""));

        if message.is_empty() {
            tracing::warn!("No peer information received - closing connection.");
            return Err(Error::InvalidPeer(
                "No peer information received - closing connection.".to_string(),
            ));
        }

        // find a client that can de-envelope the message - this is the
        // client that we will be connecting to
        let clients: Vec<ClientConfig> = clients
            .iter()
            .filter(|client| {
                // note, could use
                // deenvelope_message::<SecretKey>(message.clone(), &client.inner_key, &client.outer_key).is_ok()
                // but then we would lose tracing messages - these are very helpful
                // to debug issues

                // Un-mask the salts unless the client advertised the plain
                // format (finding F15). Legacy clients XOR the salts with the
                // pre-shared keys; the un-masking key is the client's own key,
                // which is why this is done per candidate client here.
                let (eff_inner_salt, eff_outer_salt) = if client_salt_is_plain {
                    (inner_key_salt.clone(), outer_key_salt.clone())
                } else {
                    (
                        inner_key_salt.xor(client.outer_key().expose_secret()),
                        outer_key_salt.xor(client.inner_key().expose_secret()),
                    )
                };

                match deenvelope_message::<Handshake>(
                    message.clone(),
                    &client.inner_key(),
                    &client.outer_key(),
                    &eff_inner_salt,
                    &eff_outer_salt,
                ) {
                    Ok(_) => {
                        tracing::info!(
                            "Client {:?} authenticated for address: {}",
                            client.name(),
                            client_ip
                        );
                        true
                    }
                    Err(_) => false,
                }
            })
            .cloned()
            .collect();

        if clients.len() > 1 {
            tracing::warn!(
                "Multiple matching peers found for address: {} - \
                    {:?}. Ignoring all but the first...",
                client_ip,
                clients
            );
        }

        // Taken via `first()` rather than `[0]` so that "no peer matched" is
        // a single error path that cannot panic - see
        // docs/specifications/security-review-2.md (finding R1).
        let Some(peer) = clients.first().cloned() else {
            tracing::warn!(
                "No matching peer could authenticate for address: {}",
                client_ip
            );
            return Err(Error::InvalidPeer(
                "No matching peer could authenticate for address.".to_string(),
            ));
        };

        let peer_name = peer.name();
        let peer_zone = peer.zone();

        if peer_name.is_empty() {
            tracing::warn!("Peer must have a name to handle a connection.");
            return Err(Error::InvalidPeer(
                "Peer must have a name to handle a connection.".to_string(),
            ));
        }

        tracing::info!(
            "Initiating connection: {:?} <=> {:?}",
            service_name,
            peer_name
        );

        // we have found the right client to xor the salts
        // Un-mask the selected peer's salts (unless plain - see the filter above).
        let inner_key_salt = if client_salt_is_plain {
            inner_key_salt
        } else {
            inner_key_salt.xor(peer.outer_key().expose_secret())
        };
        let outer_key_salt = if client_salt_is_plain {
            outer_key_salt
        } else {
            outer_key_salt.xor(peer.inner_key().expose_secret())
        };

        // the peer has sent us the new session outer key that should be used,
        // wrapped in the client/server inner and outer keys
        let handshake = deenvelope_message::<Handshake>(
            message,
            &peer.inner_key(),
            &peer.outer_key(),
            &inner_key_salt,
            &outer_key_salt,
        )
        .with_context(|| "Error de-enveloping message - closing connection.")?;

        if !check_handshake_replay(&peer_name, &peer_zone, handshake.epoch, handshake.nonce).await {
            tracing::warn!(
                "Rejected replayed (or too-old) Handshake from {}@{} (nonce {:?})",
                peer_name,
                peer_zone,
                handshake.nonce
            );
            return Err(Error::InvalidPeer(
                "Rejected replayed Handshake - closing connection.".to_string(),
            ));
        }

        let outer_key = handshake.session_key.clone();

        // Reject a null (all-zero) session key from the peer (finding F15) -
        // see the matching check on the client side.
        if outer_key.expose_secret().is_null() {
            tracing::warn!("Rejected null session key from client - closing connection.");
            return Err(Error::InvalidPeer(
                "Peer sent a null session key - closing connection.".to_string(),
            ));
        }

        let peer_engine = handshake.engine;
        let peer_version = handshake.version;

        // we will create a new session inner key and send it back to the
        // client, wrapped in the client/server inner key and session outer key
        let inner_key = Key::generate();
        let handshake_nonce = take_handshake_nonce(&peer_name, &peer_zone).await;

        let handshake = Handshake {
            session_key: inner_key.clone(),
            engine: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            nonce: Some(handshake_nonce),
            epoch: Some(crate::anti_replay::process_epoch()),
        };

        let response = envelope_message(
            handshake,
            &peer.inner_key(),
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        )
        .with_context(|| "Error enveloping message - closing connection.")?;

        outgoing
            .send(response)
            .await
            .with_context(|| "Error sending response to peer")?;

        // the peer will now send us its PeerDetails
        let message = incoming.next().await.ok_or_else(|| {
            tracing::warn!("No peer information received - closing connection.");
            Error::InvalidPeer("No peer information received - closing connection.".to_string())
        })??;

        let peer_details = deenvelope_message::<PeerDetails>(
            message,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        )
        .with_context(|| "Error de-enveloping message - closing connection.")?;

        if !check_handshake_replay(
            &peer_name,
            &peer_zone,
            peer_details.epoch(),
            peer_details.nonce(),
        )
        .await
        {
            tracing::warn!(
                "Rejected replayed (or too-old) PeerDetails from {}@{} (nonce {:?})",
                peer_name,
                peer_zone,
                peer_details.nonce()
            );
            return Err(Error::InvalidPeer(
                "Rejected replayed PeerDetails - closing connection.".to_string(),
            ));
        }

        // captured now, before `peer_details` is shadowed below by the
        // `PeerDetails` we send back describing ourselves.
        let peer_supports_nonce = peer_details.supports_nonce();

        tracing::info!(
            "Connected to peer {}, using engine {}, version {}",
            peer_details,
            peer_engine,
            peer_version
        );

        if peer_details.name() != peer_name {
            tracing::warn!(
                "Peer name does not match expected name: {} != {}",
                peer_details.name(),
                peer_name
            );
            return Err(Error::InvalidPeer(
                "Peer name does not match expected name - closing connection.".to_string(),
            ));
        }

        if peer_details.zone() != peer_zone {
            tracing::warn!(
                "Peer zone does not match expected zone: {} != {}",
                peer_details.zone(),
                peer.zone()
            );
            return Err(Error::InvalidPeer(
                "Peer zone does not match expected zone - closing connection.".to_string(),
            ));
        }

        if peer_details.version() != 2 {
            tracing::warn!(
                "Peer version does not match expected version: {} != 2",
                peer_details.version()
            );
            return Err(Error::InvalidPeer(
                "Peer version does not match expected version - closing connection.".to_string(),
            ));
        }

        // Peer is now fully authenticated (key possession + name + zone +
        // version). Release the unauthenticated-connection slot so long-lived
        // authenticated peers never occupy the pool (finding F11); any
        // remaining work below runs on behalf of a trusted peer.
        drop(permit.take());

        // Stand the handshake watchdog down (finding R21) - everything from
        // here on is a long-lived authenticated connection, which must not be
        // subject to the pre-authentication deadline.
        if let Some(authenticated) = authenticated.take() {
            let _ = authenticated.send(());
        }

        // now we know that the peer is valid, check to see if either we or the
        // peer are 'standby' (secondary), and so would need to wait until
        // the primary fails before completing the connection
        let standby: StandbyStatus = exchange::check_standby(&peer_name, &peer_zone)
            .await
            .with_context(|| "Error checking if peer is standby")?;

        tracing::info!(
            "Peer {}@{} is {}",
            peer_name,
            peer_zone,
            standby.to_string()
        );

        // now send back our PeerDetials
        let peer_details_nonce = take_handshake_nonce(&peer_name, &peer_zone).await;
        let peer_details =
            PeerDetails::new(&service_name, &peer_zone, &standby, peer_details_nonce);

        let message = envelope_message(
            peer_details,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        )?;

        outgoing
            .send(message)
            .await
            .with_context(|| "Error sending response to peer - closing connection")?;

        if !standby.is_primary() {
            // get a RAII object to increment the number of secondary
            // connections for this peer
            let waiter = exchange::get_standby_waiter(&peer_name, &peer_zone).await?;

            tracing::debug!("Peer is standby - checking status");

            if standby.server_is_secondary() {
                tracing::warn!("Server is a secondary connection - disconnecting!");

                // we are a secondary server - the peer should disconnect and
                // try to connect to the primary
                return Err(Error::ServerIsSecondary(
                    "Server is standby - closing connection.".to_string(),
                ));
            }

            let mut client_is_secondary = standby.client_is_secondary();

            while client_is_secondary {
                tracing::debug!("While loop iteration {}", client_is_secondary);
                tracing::debug!(
                    "Client {}@{} is secondary - checking status...",
                    peer_name,
                    peer_zone
                );

                // the peer is a secondary client - we will keep communicating
                // with them until the primary fails, and can then switch over
                // to them as needed - first, wait for the peer to ask us
                // to check the status again
                let message = incoming.next().await.ok_or_else(|| {
                    tracing::warn!("No standby request received - closing connection.");
                    Error::InvalidPeer(
                        "No standby request received - closing connection.".to_string(),
                    )
                })??;

                let _ = deenvelope_message::<CheckStandby>(
                    message,
                    &inner_key,
                    &outer_key,
                    &inner_key_salt,
                    &outer_key_salt,
                )
                .with_context(|| "Error de-enveloping message - closing connection.")?;

                // check to see the new standby status
                let standby: StandbyStatus = exchange::check_standby(&peer_name, &peer_zone)
                    .await
                    .with_context(|| "Error checking if peer is standby")?;

                tracing::debug!(
                    "Peer {}@{} is now {}",
                    peer_name,
                    peer_zone,
                    standby.to_string()
                );

                // send back the new status
                let message = envelope_message(
                    standby.clone(),
                    &inner_key,
                    &outer_key,
                    &inner_key_salt,
                    &outer_key_salt,
                )?;

                outgoing
                    .send(message)
                    .await
                    .with_context(|| "Error sending response to peer - closing connection")?;

                if standby.server_is_secondary() {
                    tracing::warn!(
                        "Server is a secondary connection - disconnecting {}@{}!",
                        peer_name,
                        peer_zone
                    );

                    // we are a standby server - the peer should disconnect and
                    // try to connect to the primary
                    return Err(Error::ServerIsSecondary(format!(
                        "Server is standby - closing connection {}@{}.",
                        peer_name, peer_zone
                    )));
                }

                if standby.is_primary() {
                    // this is now a primary connection - we can continue from here
                    tracing::info!(
                        "Connection for {}@{} is now primary - continuing",
                        peer_name,
                        peer_zone
                    );

                    client_is_secondary = false;
                }
            }

            // make sure we've dropped the waiter (should be automatic)
            drop(waiter);
        }

        tracing::info!("Handshake complete!");

        // create a new channel for sending messages
        let (tx, rx) = unbounded::<TokioMessage>();

        // save this with the connection
        self.tx = Some(Arc::new(TokioMutex::new(tx)));
        self.inner_key = Some(inner_key.clone());
        self.outer_key = Some(outer_key.clone());
        self.inner_key_salt = Some(inner_key_salt.clone());
        self.outer_key_salt = Some(outer_key_salt.clone());
        self.peer = Some(peer.to_peer().clone());
        self.peer_supports_nonce = peer_supports_nonce;

        match self.state.lock() {
            Ok(mut state) => {
                state.set_connected()?;
            }
            Err(e) => {
                tracing::warn!("Error setting connection state to connected: {:?}", e);
                return Err(Error::BusyLine(
                    "Error setting connection state to connected.".to_string(),
                ));
            }
        }

        // we've now completed the handshake and can use the two session
        // keys to trust and secure both ends of the connection - we can
        // register this connection - must unregister when we close
        match exchange::register(self.clone()).await {
            Ok(_) => (),
            Err(e) => {
                tracing::warn!("Error registering connection with exchange: {:?}", e);
                return Err(Error::Any(e.into()));
            }
        }

        // handle the sending of messages to others
        let received_from_peer = incoming.try_for_each(|msg| {
            // we need to deenvelope the message
            let wrapped: NoncedPayload = match deenvelope_message(
                msg,
                &inner_key,
                &outer_key,
                &inner_key_salt,
                &outer_key_salt,
            ) {
                Ok(wrapped) => wrapped,
                Err(e) => {
                    tracing::warn!("Error de-enveloping message: {:?}", e);
                    return future::ok(());
                }
            };

            let (nonce, msg) = wrapped.into_parts();

            // check for replay and record the last time we successfully
            // received a message in the same lock scope - see
            // docs/plans/replay-protection-design.md. Fail closed (treat
            // as a replay) if the state lock itself is unavailable, since
            // we can no longer verify the message wasn't already seen.
            let accepted = match self.state.lock() {
                Ok(mut state) => {
                    let accepted = state.check_replay(nonce, self.peer_supports_nonce, &peer_name);
                    state.register_activity();
                    accepted
                }
                Err(e) => {
                    tracing::warn!(
                        "Error getting connection state lock to check for replay - \
                         dropping message: {}",
                        e
                    );
                    false
                }
            };

            if !accepted {
                tracing::warn!(
                    "Rejected replayed (or too-old) message from {}@{} (nonce {:?})",
                    peer_name,
                    peer_zone,
                    nonce
                );
                return future::ok(());
            }

            exchange::received(Message::received_from(&peer_name, &peer_zone, &msg))
                .unwrap_or_else(|e| {
                    tracing::warn!("Error handling message: {:?}", e);
                });

            future::ok(())
        });

        // handle messages that should be sent to the client (received locally
        // from other services that should be forwarded to the client via the
        // outgoing stream)
        let send_to_peer = rx.map(Ok).forward(outgoing);

        // now tell ourselves who has connected
        exchange::received(
            Command::connected(&peer_name, &peer_zone, &peer_engine, &peer_version).into(),
        )
        .with_context(|| "Error triggering /connected control message")?;

        // now tell ourselves that we have received a watchdog message
        // from this peer - this will start a periodic watchdog check
        exchange::received(Command::watchdog(&peer_name, &peer_zone).into())
            .with_context(|| "Error triggering /watchdog control message")?;

        pin_mut!(received_from_peer, send_to_peer);
        future::select(received_from_peer, send_to_peer).await;

        tracing::info!(
            "{} for {}@{} disconnected",
            &client_ip,
            peer_name,
            peer_zone
        );

        // we've exited, meaning that this connection is now closed
        self.closed_connection().await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_handshake_nonce_state_persists_and_rejects_replay_across_connections() {
        // unlike ConnectionState's ephemeral nonce state, this must NOT
        // reset per "connection attempt" - simulated here by calling
        // take/check repeatedly against the same peer identity, standing
        // in for what would otherwise be several distinct reconnects. Use
        // a name unique to this test to avoid colliding with the global
        // registry other tests might touch.
        let name = "test-handshake-nonce-persists";
        let zone = "default";

        let first = take_handshake_nonce(name, zone).await;
        let second = take_handshake_nonce(name, zone).await;
        assert_eq!(second, first + 1);

        // Same epoch throughout - i.e. the same process incarnation
        // reconnecting, which is what must not reset the window.
        let epoch = Some(crate::anti_replay::process_epoch());

        assert!(check_handshake_replay(name, zone, epoch, Some(first)).await);
        assert!(check_handshake_replay(name, zone, epoch, Some(second)).await);

        // a later "connection attempt" replaying an already-seen nonce
        // must still be rejected - proving the window survived rather
        // than resetting.
        assert!(!check_handshake_replay(name, zone, epoch, Some(first)).await);
        assert!(!check_handshake_replay(name, zone, epoch, Some(second)).await);

        // ...but the same nonces sent under a *different* epoch (the peer
        // restarted, so its counter legitimately went back) are accepted,
        // which is what stops a restart wedging the link. See
        // docs/specifications/security-review-2.md (finding R10).
        let after_restart = Some(crate::anti_replay::process_epoch() ^ 0xFFFF);
        assert!(check_handshake_replay(name, zone, after_restart, Some(first)).await);
        assert!(check_handshake_replay(name, zone, after_restart, Some(second)).await);

        // and the superseded epoch's window is still there, so the replay
        // under the *old* epoch continues to fail.
        assert!(!check_handshake_replay(name, zone, epoch, Some(first)).await);
    }

    #[test]
    fn test_enveloping() {
        let inner_key = Key::generate();
        let outer_key = Key::generate();
        #[allow(clippy::unwrap_used)]
        let inner_key_salt = Salt::generate().unwrap();
        #[allow(clippy::unwrap_used)]
        let outer_key_salt = Salt::generate().unwrap();

        let message = "Hello, world!";

        let envelope = envelope_message(
            message,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        )
        .unwrap_or_else(|e| {
            unreachable!("Error enveloping message: {:?}", e);
        });

        let deenvelope = deenvelope_message::<String>(
            envelope,
            &inner_key,
            &outer_key,
            &inner_key_salt,
            &outer_key_salt,
        )
        .unwrap_or_else(|e| {
            unreachable!("Error de-enveloping message: {:?}", e);
        });

        assert_eq!(message, deenvelope);
    }

    #[test]
    fn test_peer_details_new_supports_nonce() {
        let details = PeerDetails::new("airr", "default", &StandbyStatus::primary(), 0);
        assert!(details.supports_nonce());
    }

    #[test]
    fn test_peer_details_new_carries_its_nonce() {
        let details = PeerDetails::new("airr", "default", &StandbyStatus::primary(), 42);
        assert_eq!(details.nonce(), Some(42));
    }

    #[test]
    fn test_peer_details_without_supports_nonce_field_defaults_to_false() {
        // what a not-yet-upgraded peer's `PeerDetails` looks like on the
        // wire - it was serialised before this field existed, so it simply
        // isn't present. `#[serde(default)]` must make this deserialise as
        // `false`, the correct answer: that peer genuinely doesn't support
        // `NoncedPayload` yet.
        let json = r#"{"name":"airr","zone":"default","version":2,"standby_status":{"server_is_secondary":false,"client_is_secondary":false}}"#;
        let details: PeerDetails = serde_json::from_str(json).unwrap_or_else(|e| {
            unreachable!("deserialise: {:?}", e);
        });
        assert!(!details.supports_nonce());
    }

    #[test]
    fn test_peer_details_without_nonce_field_defaults_to_none() {
        // same wire shape as above - old peers predate both fields at
        // once, but this confirms `nonce` specifically defaults correctly
        // (see docs/plans/replay-protection-design.md §10).
        let json = r#"{"name":"airr","zone":"default","version":2,"standby_status":{"server_is_secondary":false,"client_is_secondary":false}}"#;
        let details: PeerDetails = serde_json::from_str(json).unwrap_or_else(|e| {
            unreachable!("deserialise: {:?}", e);
        });
        assert_eq!(details.nonce(), None);
    }

    #[test]
    fn test_handshake_without_nonce_field_defaults_to_none() {
        // what a not-yet-upgraded peer's `Handshake` looks like on the
        // wire - serialised before this field existed. Build a real one,
        // then strip the field from its JSON (rather than hand-writing
        // the wire format of `SecretKey`, which isn't this test's
        // concern) - `#[serde(default)]` must still deserialise it, as
        // `nonce: None`.
        let handshake = Handshake {
            session_key: Key::generate(),
            engine: "test".to_string(),
            version: "0.0.0".to_string(),
            nonce: Some(7),
            epoch: Some(11),
        };
        let mut value = serde_json::to_value(&handshake).unwrap_or_else(|e| {
            unreachable!("serialise: {:?}", e);
        });
        value
            .as_object_mut()
            .unwrap_or_else(|| unreachable!("expected a JSON object"))
            .remove("nonce");

        let handshake: Handshake = serde_json::from_value(value).unwrap_or_else(|e| {
            unreachable!("deserialise: {:?}", e);
        });
        assert_eq!(handshake.nonce, None);
    }

    #[test]
    fn test_handshake_without_epoch_field_defaults_to_none() {
        // A peer built before the `epoch` field (finding R10) sends a
        // `Handshake` without it. `#[serde(default)]` must deserialise that as
        // `epoch: None`, which gets its own replay window and so behaves
        // exactly as it did before epochs existed - this is what makes the
        // change a non-breaking addition rather than a flag day.
        let handshake = Handshake {
            session_key: Key::generate(),
            engine: "test".to_string(),
            version: "0.0.0".to_string(),
            nonce: Some(7),
            epoch: Some(11),
        };

        let mut value = serde_json::to_value(&handshake).unwrap_or_else(|e| {
            unreachable!("serialise: {:?}", e);
        });
        value
            .as_object_mut()
            .unwrap_or_else(|| unreachable!("expected a JSON object"))
            .remove("epoch");

        let handshake: Handshake = serde_json::from_value(value).unwrap_or_else(|e| {
            unreachable!("deserialise: {:?}", e);
        });
        assert_eq!(handshake.epoch, None);
        // ...and the nonce it does carry is still read normally.
        assert_eq!(handshake.nonce, Some(7));
    }

    #[test]
    fn test_peer_details_without_epoch_field_defaults_to_none() {
        let details = PeerDetails::new("peer", "default", &StandbyStatus::primary(), 3);

        let mut value = serde_json::to_value(&details).unwrap_or_else(|e| {
            unreachable!("serialise: {:?}", e);
        });
        value
            .as_object_mut()
            .unwrap_or_else(|| unreachable!("expected a JSON object"))
            .remove("epoch");

        let details: PeerDetails = serde_json::from_value(value).unwrap_or_else(|e| {
            unreachable!("deserialise: {:?}", e);
        });
        assert_eq!(details.epoch(), None);
        assert_eq!(details.nonce(), Some(3));
    }

    #[test]
    fn test_peer_details_new_carries_the_process_epoch() {
        let details = PeerDetails::new("peer", "default", &StandbyStatus::primary(), 0);
        assert_eq!(
            details.epoch(),
            Some(crate::anti_replay::process_epoch()),
            "outgoing PeerDetails must advertise this process's epoch"
        );
    }
}
