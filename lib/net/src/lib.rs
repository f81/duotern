//! The mesh transport: QUIC between nodes that know each other by key.
//!
//! A node is its key ([`NodeId`]: a hybrid Ed448 + ML-DSA-44 key's, or until
//! [`LEGACY_UNTIL`] a legacy Ed25519 one). A node reaches another over any
//! of its [`Way`]s: UDP to a LAN or public address, to its address on
//! Tailscale or Cloudflare Mesh ([`Network`], [`Interfaces`]; a tailnet the
//! process joined itself is an [`overlay`]), or, when no
//! way answers, through the Stencil relay by id ([`relay`]). Whichever way
//! answers, the TLS handshake proves the key, end to end, so a connection
//! always names a proven peer ([`PeerInfo`]).
//!
//! The node runtime (`Net`, feature `server`) binds a node's endpoint,
//! serves the protocols its `Listener`s claim and keeps a pool of
//! connections to peers (`PeerConn`), which `Link`s keep up. It stores no
//! membership. Two seams, implemented by the embedding daemon, decide where
//! to dial ([`PeerBook`]) and who may connect, per protocol
//! ([`Admission`]); [`testing`] (feature `testing`) has static
//! implementations of both and a loopback mesh. One connection carries one
//! protocol (ALPN); its changes arrive as [`PeerEvent`]s.
//!
//! The primitives the runtime is built from serve applications with their
//! own process model too (Tern's remoting):
//! - [`tls`]: node keys' certificates, QUIC/TLS configurations, pinning and the
//!   exporter a proof binds to; [`Conn`], one QUIC connection.
//! - [`infra`]: where the relay is and the HTTP(S) proxy it is reached through.
//! - [`relay`]: the node's link to the Stencil relay (a Go service, the
//!   platform repo's `apps/relay`) and its diagnostics.
//! - [`direct`]: moving a connection made through the relay to a direct path
//!   once one answers, in place.
//! - [`pins`]: `known_hosts`-style pinned keys for people's tools.
//! - [`proof`]: SSH-key proofs of a person over the TLS exporter.
//! - [`policy`]: `access.toml`, who may log in as whom.
//! - [`race`]: racing a node's ways, staggered, from per-family endpoints
//!   ([`race::Dialer`]); [`live`]: keep-alive, stall detection, backoff and
//!   rebinding; [`gate`] (feature `server`): the pre-authentication gate in
//!   front of every accepted connection.
//! - [`limit`]: the failed-authentication rate limiter.
//! - [`frame`]: length-prefixed frames on a stream.
//! - [`probe`]: whose key answers at an address.
//! - [`overlay`]: networks the process is on by itself (an embedded tailnet
//!   node), which the endpoints' socket sends their addresses' datagrams
//!   through instead of the system's network.
//! - [`tailscale`]: who a tailnet peer is (`whois`) and which peers there are,
//!   from tailscaled.
//! - [`close`]: the application close codes on a node's connections.
//!
//! Feature `server`: what serves (host certificates and key files, policy
//! files, the node runtime); off for a client-only build (a phone).
//!
//! Native targets only: there are no UDP sockets in a browser.

mod conn;
pub mod direct;
pub mod frame;
#[cfg(feature = "server")]
pub mod gate;
mod hybrid;
#[doc(hidden)]
pub mod i18n;
mod id;
pub mod infra;
pub mod limit;
pub mod live;
mod network;
mod node;
pub mod overlay;
mod peer;
pub mod pins;
#[cfg(feature = "server")]
pub mod policy;
pub mod probe;
pub mod proof;
pub mod punch;
pub mod race;
pub mod relay;
pub mod tailscale;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tls;

pub use conn::{ActivePath, BiStream, Conn, LinkStats, PathKind};
pub use id::{KeyFiles, NodeId, NodeIdKind, NodeKey, ParseNodeIdError};
pub use network::{Interfaces, Network};
pub use node::{DEFAULT_MESH_PORT, ListenError, NetError, ProtocolOpts, WayError, close};
#[cfg(feature = "server")]
pub use node::{Link, Listener, Net, NetConfig, PeerConn};
pub use noq::{ConnectionError, PathStats, RecvStream, SendStream, VarInt};
pub use peer::{
	Admission, Admit, ConnInfo, LinkState, PeerBook, PeerEvent, PeerEventKind, PeerInfo,
};
pub use proof::ProofDomain;
pub use race::{ParseWayError, Way};

/// When legacy identities stop being accepted: 2027-01-07T00:00:00Z, in
/// seconds since the Unix epoch.
///
/// Until then Ed25519 node keys, the aliases by which they vouch for
/// hybrid keys and the relay's v1–v3 registrations still work; from then
/// on they are refused. Every such decision compares the clock to a
/// threshold that defaults to this ([`tls::TlsOpts::legacy_until`]); tests
/// set `0` (already past) or `u64::MAX` (never).
pub const LEGACY_UNTIL: u64 = 1_799_280_000;

/// Whether legacy identities are still accepted under the threshold
/// `until` (seconds since the Unix epoch, [`LEGACY_UNTIL`]).
pub(crate) fn legacy_accepted(until: u64) -> bool {
	unix_now() < until
}

/// Seconds since the Unix epoch, now: the clock cutoff decisions read.
pub(crate) fn unix_now() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |since| since.as_secs())
}
