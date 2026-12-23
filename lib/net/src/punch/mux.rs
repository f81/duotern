//! The node endpoint's socket ([`Mux`]): one UDP socket QUIC, STUN and
//! hole-punch probes share (RFC 7983), with the relay link and sidecars.
//!
//! noq sends to and receives from it as from one socket. What arrives on
//! the UDP socket is told apart by its first bytes: STUN messages
//! ([`stun::is_stun`]) go to [`UdpHandle::stun_rx`], punch probes
//! ([`is_punch`]) to [`UdpHandle::punch_rx`], everything else up to noq
//! (GRO-coalesced datagrams one by one). Datagrams for a relayed peer's
//! synthetic address ([`is_relayed`]) go to the relay link, one per GSO
//! segment; those for a peer with a sidecar ([`UdpHandle::attach_sidecar`])
//! go out that socket; those for an address an [`overlay`] reaches (a
//! tailnet the process joined itself) go out a socket on that overlay, one
//! send per GSO segment; everything else goes out the UDP socket as noq's
//! own Tokio socket sends it (GSO and GRO kept). Relayed datagrams come up
//! with their peer's synthetic address, a sidecar's and an overlay's with
//! its peer's, in the family noq knows the UDP socket's peers by. Errors
//! other than a full socket buffer are logged and the datagram dropped, as
//! noq's own socket does: an error returned to noq would end the
//! connection.
//!
//! An overlay socket opens with the first datagram for its overlay and
//! address family, and is shared by the mux, its senders and its
//! [`UdpHandle`]s; it closes when they are gone, or with the first
//! datagram after its overlay was removed. A fresh mux ([`live::rebind`]
//! makes one) opens its own sockets again the same way, and the old mux's
//! close with it. A datagram that cannot go out (no socket opens while the
//! overlay's network is down, a send fails) is lost, as one on the UDP
//! socket would be. What an overlay socket receives joins the sidecars'
//! queue; STUN messages and probes among it are dropped, as a sidecar
//! drops them, and a mux that is gone hears nothing.
//!
//! A receive error returned to noq ends the endpoint for good, so a UDP
//! socket the system took away (iOS reclaims a suspended app's sockets:
//! receives then fail with `ENOTCONN`, sends with `EPIPE`) is replaced by
//! a fresh one on its address instead; its connections
//! carry on from there as from a new path, and relayed ones never notice.

use std::{
	collections::HashMap,
	fmt,
	future::Future,
	io::{self, IoSliceMut},
	net::{IpAddr, SocketAddr},
	num::NonZeroUsize,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Context, Poll, ready},
	time::{Duration, Instant},
};

use bytes::Bytes;
use futures_core::Stream;
use noq::{
	AsyncUdpSocket, UdpSender,
	udp::{RecvMeta, Transmit, UdpSocketState},
};
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use tokio::io::Interest;

use super::stun;
use crate::{
	direct::Permits,
	live, overlay,
	overlay::{Deliver, Overlay, OverlaySocket},
	relay::{RelayLink, Relayed, is_relayed},
};

/// What every hole-punch probe starts with.
///
/// A zero first byte, which QUIC's fixed bit rules out, and no STUN magic
/// cookie after it.
pub const PUNCH_MAGIC: &[u8] = b"\0punch";

/// How often a failing UDP send is logged at most.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// STUN messages held for [`UdpHandle::stun_rx`]; more are dropped.
const STUN_QUEUE: usize = 128;

/// Punch probes held for [`UdpHandle::punch_rx`]; more are dropped.
const PUNCH_QUEUE: usize = 512;

/// Sidecar datagrams held for noq; more are dropped.
const SIDECAR_QUEUE: usize = 1024;

/// The largest UDP payload a sidecar receives.
const SIDECAR_BUF: usize = 65_535;

/// What [`Mux::poll_recv`] reads from, in turn: UDP, relay, sidecars.
const SOURCES: u8 = 3;

/// Whether `packet` is a hole-punch probe.
#[must_use]
pub fn is_punch(packet: &[u8]) -> bool {
	packet.starts_with(PUNCH_MAGIC)
}

/// A datagram the [`Mux`] set aside from QUIC (a STUN message, a punch
/// probe) or a sidecar received, with its sender.
#[derive(Clone, Debug)]
pub struct RawPacket {
	/// The sender.
	pub from: SocketAddr,
	/// The datagram.
	pub data: Bytes,
}

/// `addr` with an IPv4-mapped IPv6 address as plain IPv4.
const fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// `to` as a socket bound at `local` addresses it: IPv4 mapped into IPv6
/// for an IPv6 (dual-stack) socket, mapped IPv4 unmapped for an IPv4 one.
const fn in_family(local: SocketAddr, to: SocketAddr) -> SocketAddr {
	match (local, to) {
		(SocketAddr::V6(_), SocketAddr::V4(v4)) => {
			SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
		},
		(SocketAddr::V4(_), SocketAddr::V6(_)) => canonical(to),
		_ => to,
	}
}

/// The UDP socket a [`Mux`], its senders and its [`UdpHandle`]s share: the
/// one in use, until the system takes it away ([`Udp::replace`]).
#[derive(Clone)]
struct Udp(Arc<RwLock<Arc<Bound>>>);

/// A UDP socket, registered with Tokio.
struct Bound {
	/// The socket.
	io:    tokio::net::UdpSocket,
	/// noq's state for it (GSO, GRO, ECN, MTU options).
	state: UdpSocketState,
	/// Where it is bound: a fresh socket takes the address again.
	addr:  SocketAddr,
}

impl Bound {
	/// `socket` (bound, not yet registered with Tokio), registered.
	fn new(socket: std::net::UdpSocket) -> io::Result<Self> {
		let addr = socket.local_addr()?;
		let state = UdpSocketState::new((&socket).into())?;
		let io = tokio::net::UdpSocket::from_std(socket)?;
		Ok(Self { io, state, addr })
	}
}

impl Udp {
	/// The socket in use, held: [`Self::replace`] waits for it.
	fn current(&self) -> RwLockReadGuard<'_, Arc<Bound>> {
		self.0.read()
	}

	/// Replaces `taken`, the socket the system took away (`why`), with a
	/// fresh one on its address (a server's port stays the one its peers
	/// dial), or on another port of its IP while something still holds the
	/// taken one open; nothing when another caller replaced it already.
	///
	/// # Errors
	/// When no socket can be bound.
	fn replace(&self, taken: Arc<Bound>, why: &io::Error) -> io::Result<()> {
		let mut current = self.0.write();
		if !Arc::ptr_eq(&current, &taken) {
			return Ok(());
		}
		let addr = taken.addr;
		// The taken socket keeps its port until it closes: another port
		// stands in while it does.
		*current = Arc::new(Bound::new(live::bind_udp(SocketAddr::new(addr.ip(), 0))?)?);
		drop(taken);
		if let Ok(bound) = live::bind_udp(addr).and_then(Bound::new) {
			*current = Arc::new(bound);
		}
		tracing::info!(
			error = %why,
			from = %addr,
			to = %current.addr,
			"the system took the node's UDP socket; moved to a fresh one"
		);
		Ok(())
	}
}

/// The port-guess sockets a [`Mux`] reaches some peers through instead of
/// its UDP socket, by canonical peer address.
struct Sidecars {
	/// What [`Sidecar::last_active`] counts from.
	epoch: Instant,
	/// Each peer's sidecar.
	peers: RwLock<HashMap<SocketAddr, Arc<Sidecar>>>,
}

/// A socket that reached one peer by port guessing, kept for it.
struct Sidecar {
	/// The socket.
	socket:      tokio::net::UdpSocket,
	/// The peer, as the socket addresses it.
	to:          SocketAddr,
	/// When it last carried a datagram either way (milliseconds since
	/// [`Sidecars::epoch`]).
	last_active: AtomicU64,
}

impl Sidecars {
	/// None yet.
	fn new() -> Self {
		Self { epoch: Instant::now(), peers: RwLock::default() }
	}

	/// `at` as milliseconds since the epoch.
	fn millis(&self, at: Instant) -> u64 {
		u64::try_from(at.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
	}

	/// The sidecar for `peer`, if it has one.
	fn find(&self, peer: SocketAddr) -> Option<Arc<Sidecar>> {
		self.peers.read().get(&canonical(peer)).cloned()
	}

	/// Whether `sidecar` is still the one for `peer` (canonical).
	fn holds(&self, peer: SocketAddr, sidecar: &Arc<Sidecar>) -> bool {
		self
			.peers
			.read()
			.get(&peer)
			.is_some_and(|held| Arc::ptr_eq(held, sidecar))
	}
}

impl Sidecar {
	/// Sends `transmit` to the peer, one datagram per GSO segment.
	///
	/// # Errors
	/// `WouldBlock` when the socket takes none of it (a full buffer later
	/// drops the remaining segments, as lost datagrams); a send error.
	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		let size = transmit
			.segment_size
			.unwrap_or(transmit.contents.len())
			.max(1);
		for (sent, segment) in transmit.contents.chunks(size).enumerate() {
			match self.socket.try_send_to(segment, self.to) {
				Ok(_) => {},
				Err(error) if sent > 0 && error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}
}

/// The sockets a [`Mux`] has open on [`Overlay`]s, shared by it, its senders
/// and its [`UdpHandle`]s.
struct Overlays {
	/// Where the UDP socket is bound: the family noq knows peers by.
	local: SocketAddr,
	/// Hands what the sockets receive to the [`Mux`] (the sidecars' queue).
	tx:    flume::Sender<RawPacket>,
	/// The registry's version ([`overlay::epoch`]) the sockets were last
	/// checked against.
	seen:  AtomicU64,
	/// The sockets open.
	held:  Mutex<Vec<Held>>,
}

/// A socket open on an overlay.
struct Held {
	/// The overlay.
	overlay: Arc<dyn Overlay>,
	/// Whether the socket is an IPv6 one (else IPv4).
	v6:      bool,
	/// The socket.
	socket:  Arc<dyn OverlaySocket>,
}

impl Overlays {
	/// None open yet; datagrams they receive go to `tx`, from senders
	/// named in the family of `local`, the UDP socket's address.
	fn new(local: SocketAddr, tx: flume::Sender<RawPacket>) -> Arc<Self> {
		Arc::new(Self { local, tx, seen: AtomicU64::new(0), held: Mutex::default() })
	}

	/// Sends `contents` (one datagram per `segment_size`, when it is
	/// several) to `to` over the overlay that reaches it; `None` when none
	/// does and the UDP socket carries it. The send itself never blocks.
	///
	/// A process that never added an overlay costs one atomic load.
	///
	/// # Errors
	/// When no socket opens on the overlay or it drops a datagram.
	fn send(
		&self,
		to: SocketAddr,
		contents: &[u8],
		segment_size: Option<usize>,
	) -> Option<io::Result<()>> {
		let epoch = overlay::epoch();
		if epoch == 0 {
			return None;
		}
		if self.seen.load(Ordering::Relaxed) != epoch {
			self.seen.store(epoch, Ordering::Relaxed);
			self.close_removed();
		}
		let to = canonical(to);
		let overlay = overlay::reaching(to.ip())?;
		Some(self.socket(&overlay, to.ip()).and_then(|socket| {
			let size = segment_size.unwrap_or(contents.len()).max(1);
			contents
				.chunks(size)
				.try_for_each(|segment| socket.send(to, segment))
		}))
	}

	/// The socket on `overlay` for `ip`'s family, opened if none is.
	///
	/// # Errors
	/// When the overlay opens none.
	fn socket(&self, overlay: &Arc<dyn Overlay>, ip: IpAddr) -> io::Result<Arc<dyn OverlaySocket>> {
		let v6 = ip.is_ipv6();
		let mut held = self.held.lock();
		if let Some(open) = held
			.iter()
			.find(|open| open.v6 == v6 && Arc::ptr_eq(&open.overlay, overlay))
		{
			return Ok(Arc::clone(&open.socket));
		}
		let local = self.local;
		let tx = self.tx.clone();
		let deliver: Deliver = Arc::new(move |from: SocketAddr, datagram: &[u8]| {
			// Stray STUN and probes are no QUIC: noq never sees them.
			if stun::is_stun(datagram) || is_punch(datagram) {
				return;
			}
			let packet = RawPacket {
				from: in_family(local, canonical(from)),
				data: Bytes::copy_from_slice(datagram),
			};
			// A full queue drops it; a mux that is gone hears nothing.
			let _ = tx.try_send(packet);
		});
		let socket = overlay.socket(ip, deliver)?;
		held.push(Held { overlay: Arc::clone(overlay), v6, socket: Arc::clone(&socket) });
		Ok(socket)
	}

	/// Closes the sockets of overlays that are no longer added.
	fn close_removed(&self) {
		let removed = {
			let mut held = self.held.lock();
			let (kept, removed): (Vec<_>, Vec<_>) = std::mem::take(&mut *held)
				.into_iter()
				.partition(|open| overlay::contains(&open.overlay));
			*held = kept;
			removed
		};
		// Closing may wait for the overlay's own threads: not under the lock.
		drop(removed);
	}
}

/// Whether a failure may be logged now, at most once per [`LOG_EVERY`]
/// ([`log_failed`] and [`log_overlay_failed`] share `last_error`).
fn log_due(last_error: &mut Option<Instant>) -> bool {
	let now = Instant::now();
	let due = last_error.is_none_or(|last| now.duration_since(last) > LOG_EVERY);
	if due {
		*last_error = Some(now);
	}
	due
}

/// Logs a failed send of `transmit`, at most once per [`LOG_EVERY`].
fn log_failed(last_error: &mut Option<Instant>, error: &io::Error, transmit: &Transmit<'_>) {
	if log_due(last_error) {
		tracing::warn!(
			%error,
			destination = %transmit.destination,
			len = transmit.contents.len(),
			"the node's UDP send failed"
		);
	}
}

/// Logs a failed send of `transmit` over an overlay, at most once per
/// [`LOG_EVERY`].
fn log_overlay_failed(
	last_error: &mut Option<Instant>,
	error: &io::Error,
	transmit: &Transmit<'_>,
) {
	if log_due(last_error) {
		tracing::warn!(
			%error,
			destination = %transmit.destination,
			len = transmit.contents.len(),
			"the node's overlay send failed"
		);
	}
}

/// The punch machinery's side of a [`Mux`]: the STUN messages and probes it
/// set aside, raw sends from its UDP socket, permits and sidecars.
#[derive(Clone)]
pub struct UdpHandle {
	/// The UDP socket.
	udp:        Udp,
	/// The STUN messages received.
	stun_rx:    flume::Receiver<RawPacket>,
	/// The punch probes received.
	punch_rx:   flume::Receiver<RawPacket>,
	/// Where an endpoint that serves may send direct datagrams.
	permits:    Option<Arc<Permits>>,
	/// The sidecars.
	sidecars:   Arc<Sidecars>,
	/// Hands what sidecars receive to the [`Mux`].
	sidecar_tx: flume::Sender<RawPacket>,
	/// The sockets on overlays.
	overlays:   Arc<Overlays>,
}

impl UdpHandle {
	/// Where the UDP socket is bound.
	pub fn local_addr(&self) -> SocketAddr {
		self.udp.current().addr
	}

	/// Sends `payload` to `to` from the UDP socket, past noq and the permits.
	///
	/// An IPv4 `to` is mapped into IPv6 for a dual-stack socket. A `to` an
	/// [`overlay`] reaches goes over it instead; nothing a probe's reply
	/// carries comes back from there, as the overlay's sockets drop STUN
	/// messages and probes.
	///
	/// # Errors
	/// When the socket refuses the datagram.
	pub async fn send_raw(&self, to: SocketAddr, payload: &[u8]) -> io::Result<()> {
		if let Some(sent) = self.overlays.send(to, payload, None) {
			return sent;
		}
		let bound = Arc::clone(&self.udp.current());
		bound.io.send_to(payload, in_family(bound.addr, to)).await?;
		Ok(())
	}

	/// The STUN messages the UDP socket received (each to one receiver).
	pub fn stun_rx(&self) -> flume::Receiver<RawPacket> {
		self.stun_rx.clone()
	}

	/// The punch probes the UDP socket received (each to one receiver).
	pub fn punch_rx(&self) -> flume::Receiver<RawPacket> {
		self.punch_rx.clone()
	}

	/// Lets noq send direct datagrams to `addr` for `for_`.
	///
	/// Only an endpoint that serves checks permits; one that only dials
	/// sends anywhere.
	pub fn permit(&self, addr: SocketAddr, for_: Duration) {
		if let Some(permits) = &self.permits {
			permits.permit(addr, for_, Instant::now());
		}
	}

	/// Carries noq's datagrams to and from `peer` over `socket` instead.
	///
	/// `socket` reached `peer` by port guessing. It carries the peer until
	/// neither way carries a datagram for `idle`, and replaces any sidecar
	/// `peer` had.
	pub fn attach_sidecar(&self, socket: tokio::net::UdpSocket, peer: SocketAddr, idle: Duration) {
		let key = canonical(peer);
		// The address noq knows the peer by: its UDP socket's family.
		let from = in_family(self.local_addr(), key);
		let to = socket
			.local_addr()
			.map_or(key, |local| in_family(local, key));
		let sidecars = Arc::clone(&self.sidecars);
		let sidecar = Arc::new(Sidecar {
			socket,
			to,
			last_active: AtomicU64::new(sidecars.millis(Instant::now())),
		});
		sidecars.peers.write().insert(key, Arc::clone(&sidecar));
		let tx = self.sidecar_tx.clone();
		tokio::spawn(async move {
			let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
			let mut buf = vec![0_u8; SIDECAR_BUF];
			let mut wait = idle;
			loop {
				match tokio::time::timeout(wait, sidecar.socket.recv_from(&mut buf)).await {
					Ok(Ok((len, sender))) => {
						if canonical(sender) != key {
							continue;
						}
						let now = sidecars.millis(Instant::now());
						sidecar.last_active.store(now, Ordering::Relaxed);
						wait = idle;
						let datagram = &buf[..len];
						// Stray STUN and probes are no QUIC: noq never sees them.
						if stun::is_stun(datagram) || is_punch(datagram) {
							continue;
						}
						let packet = RawPacket { from, data: Bytes::copy_from_slice(datagram) };
						if let Err(flume::TrySendError::Disconnected(_)) = tx.try_send(packet) {
							break;
						}
					},
					// An ICMP unreachable, as Windows reports it: the
					// socket carries on.
					Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => {},
					Ok(Err(error)) => {
						tracing::debug!(%error, peer = %key, "a sidecar UDP socket failed");
						break;
					},
					Err(_) => {
						if tx.is_disconnected() || !sidecars.holds(key, &sidecar) {
							break;
						}
						let quiet = sidecars
							.millis(Instant::now())
							.saturating_sub(sidecar.last_active.load(Ordering::Relaxed));
						if quiet >= idle_ms {
							break;
						}
						wait = Duration::from_millis(idle_ms - quiet);
					},
				}
			}
			let mut peers = sidecars.peers.write();
			if peers
				.get(&key)
				.is_some_and(|held| Arc::ptr_eq(held, &sidecar))
			{
				peers.remove(&key);
			}
		});
	}
}

impl fmt::Debug for UdpHandle {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("UdpHandle")
			.field("udp", &self.udp.current().addr)
			.field("sidecars", &self.sidecars.peers.read().len())
			.finish_non_exhaustive()
	}
}

/// The node endpoint's socket: UDP, the relay link, sidecars, and sockets on
/// overlays.
///
/// STUN and probes on the UDP socket are set aside for the [`UdpHandle`];
/// noq gets the rest.
pub struct Mux {
	/// The UDP socket.
	udp:      Udp,
	/// The relay link, and the stream of what it received.
	relay:    Option<(RelayLink, Pin<Box<flume::r#async::RecvStream<'static, Relayed>>>)>,
	/// What the sidecars received for noq.
	sidecar:  Pin<Box<flume::r#async::RecvStream<'static, RawPacket>>>,
	/// The sidecars, for the senders.
	sidecars: Arc<Sidecars>,
	/// The sockets on overlays, for the senders.
	overlays: Arc<Overlays>,
	/// Which source is read first next time (they rotate, so none starves
	/// another).
	turn:     u8,
	/// Where an endpoint that serves may send direct datagrams; what it
	/// hears is told to them.
	permits:  Option<Arc<Permits>>,
	/// Takes the STUN messages the UDP socket receives.
	stun_tx:  flume::Sender<RawPacket>,
	/// Takes the punch probes the UDP socket receives.
	punch_tx: flume::Sender<RawPacket>,
}

impl Mux {
	/// The socket over `socket` (bound, not yet registered with Tokio) and
	/// `relay`, with the punch machinery's handle on it.
	///
	/// # Errors
	/// When noq cannot set the socket's options or Tokio cannot register
	/// it.
	pub(crate) fn new(
		socket: std::net::UdpSocket,
		relay: Option<RelayLink>,
		permits: Option<Arc<Permits>>,
	) -> io::Result<(Self, UdpHandle)> {
		let udp = Udp(Arc::new(RwLock::new(Arc::new(Bound::new(socket)?))));
		let relay = relay.map(|link| {
			let stream = Box::pin(link.inbound().into_stream());
			(link, stream)
		});
		let (stun_tx, stun_rx) = flume::bounded(STUN_QUEUE);
		let (punch_tx, punch_rx) = flume::bounded(PUNCH_QUEUE);
		let (sidecar_tx, sidecar_rx) = flume::bounded(SIDECAR_QUEUE);
		let sidecars = Arc::new(Sidecars::new());
		let overlays = Overlays::new(udp.current().addr, sidecar_tx.clone());
		let handle = UdpHandle {
			udp: udp.clone(),
			stun_rx,
			punch_rx,
			permits: permits.clone(),
			sidecars: Arc::clone(&sidecars),
			sidecar_tx,
			overlays: Arc::clone(&overlays),
		};
		let mux = Self {
			udp,
			relay,
			sidecar: Box::pin(sidecar_rx.into_stream()),
			sidecars,
			overlays,
			turn: 0,
			permits,
			stun_tx,
			punch_tx,
		};
		Ok((mux, handle))
	}

	/// Fills `bufs` and `meta` with QUIC from the UDP socket, or registers
	/// to be woken; a socket the system took away is replaced first
	/// ([`Udp::replace`]).
	fn poll_udp(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		// A batch of nothing but STUN and probes reads on; Tokio's task
		// budget (spent by `poll_recv_ready`) bounds a flood of them.
		loop {
			let udp = self.udp.current();
			ready!(udp.io.poll_recv_ready(cx))?;
			let received = udp
				.io
				.try_io(Interest::READABLE, || udp.state.recv((&udp.io).into(), bufs, meta));
			match received {
				Ok(count) => {
					let kept = self.demux(bufs, &mut meta[..count]);
					if kept > 0 {
						return Poll::Ready(Ok(kept));
					}
				},
				Err(error) if error.kind() == io::ErrorKind::WouldBlock => {},
				Err(error) if error.kind() == io::ErrorKind::NotConnected => {
					let taken = Arc::clone(&udp);
					drop(udp);
					self.udp.replace(taken, &error)?;
				},
				Err(error) => return Poll::Ready(Err(error)),
			}
		}
	}

	/// Sets the STUN messages and punch probes among the received `meta`
	/// aside, moving what noq gets to the front; returns how many entries
	/// that is.
	fn demux(&self, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> usize {
		let heard = self
			.permits
			.as_ref()
			.map(|permits| (permits, Instant::now()));
		let mut last_heard = None;
		let mut kept = 0;
		for i in 0..meta.len() {
			let got = meta[i];
			let len = self.sift(&mut bufs[i][..got.len], got.addr, got.stride);
			if len == 0 {
				continue;
			}
			if kept != i {
				let (front, back) = bufs.split_at_mut(i);
				front[kept][..len].copy_from_slice(&back[0][..len]);
			}
			let mut keep = got;
			keep.len = len;
			keep.stride = got.stride.min(len);
			meta[kept] = keep;
			if let Some((permits, now)) = heard
				&& last_heard != Some(got.addr)
			{
				permits.heard(got.addr, now);
				last_heard = Some(got.addr);
			}
			kept += 1;
		}
		kept
	}

	/// Sets the STUN messages and punch probes among the datagrams in `buf`
	/// (from `from`, each `stride` long when GRO coalesced several) aside;
	/// the rest close up at its start, and their length is returned.
	fn sift(&self, buf: &mut [u8], from: SocketAddr, stride: usize) -> usize {
		let len = buf.len();
		let stride = if stride == 0 { len } else { stride };
		let mut start = 0;
		let mut end = 0;
		while start < len {
			let next = (start + stride).min(len);
			let datagram = &buf[start..next];
			let aside = if stun::is_stun(datagram) {
				Some(&self.stun_tx)
			} else if is_punch(datagram) {
				Some(&self.punch_tx)
			} else {
				None
			};
			if let Some(tx) = aside {
				// A full queue drops it, as a lost datagram.
				let _ = tx.try_send(RawPacket {
					from: canonical(from),
					data: Bytes::copy_from_slice(datagram),
				});
			} else {
				if end != start {
					buf.copy_within(start..next, end);
				}
				end += next - start;
			}
			start = next;
		}
		end
	}

	/// Fills `bufs` and `meta` with relayed datagrams, one each, or
	/// registers to be woken.
	fn poll_relay(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<usize> {
		let Some((_, stream)) = &mut self.relay else {
			return Poll::Pending;
		};
		fill(stream.as_mut(), cx, bufs, meta, |relayed| (relayed.from, relayed.datagram))
	}

	/// Fills `bufs` and `meta` with what sidecars received, one datagram
	/// each, or registers to be woken.
	fn poll_sidecar(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<usize> {
		fill(self.sidecar.as_mut(), cx, bufs, meta, |packet| (packet.from, packet.data))
	}
}

/// Fills `bufs` and `meta` from `stream`, one datagram each (`split` gives
/// an item's sender and bytes), or registers to be woken.
fn fill<S: Stream + ?Sized>(
	mut stream: Pin<&mut S>,
	cx: &mut Context<'_>,
	bufs: &mut [IoSliceMut<'_>],
	meta: &mut [RecvMeta],
	split: impl Fn(S::Item) -> (SocketAddr, Bytes),
) -> Poll<usize> {
	let mut filled = 0;
	for (buf, meta) in bufs.iter_mut().zip(meta.iter_mut()) {
		let Poll::Ready(Some(item)) = stream.as_mut().poll_next(cx) else {
			break;
		};
		let (from, datagram) = split(item);
		let len = datagram.len().min(buf.len());
		buf[..len].copy_from_slice(&datagram[..len]);
		let mut got = RecvMeta::default();
		got.addr = from;
		got.len = len;
		got.stride = len;
		*meta = got;
		filled += 1;
	}
	if filled == 0 {
		Poll::Pending
	} else {
		Poll::Ready(filled)
	}
}

impl fmt::Debug for Mux {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Mux")
			.field("udp", &self.udp.current().addr)
			.field("relay", &self.relay.is_some())
			.field("sidecars", &self.sidecars.peers.read().len())
			.finish_non_exhaustive()
	}
}

impl AsyncUdpSocket for Mux {
	fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
		Box::pin(MuxSender {
			udp:        self.udp.clone(),
			relay:      self.relay.as_ref().map(|(link, _)| link.clone()),
			sidecars:   Arc::clone(&self.sidecars),
			overlays:   Arc::clone(&self.overlays),
			permits:    self.permits.clone(),
			writable:   None,
			last_error: None,
		})
	}

	fn poll_recv(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		let first = self.turn;
		self.turn = (first + 1) % SOURCES;
		for offset in 0..SOURCES {
			let polled = match (first + offset) % SOURCES {
				0 => self.poll_udp(cx, bufs, meta),
				1 => self.poll_relay(cx, bufs, meta).map(Ok),
				_ => self.poll_sidecar(cx, bufs, meta).map(Ok),
			};
			if polled.is_ready() {
				return polled;
			}
		}
		Poll::Pending
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok(self.udp.current().addr)
	}

	fn max_receive_segments(&self) -> NonZeroUsize {
		self.udp.current().state.gro_segments()
	}

	fn may_fragment(&self) -> bool {
		self.udp.current().state.may_fragment()
	}
}

/// One task's sender on a [`Mux`].
struct MuxSender {
	/// The UDP socket.
	udp:        Udp,
	/// The relay link.
	relay:      Option<RelayLink>,
	/// The sidecars.
	sidecars:   Arc<Sidecars>,
	/// The sockets on overlays.
	overlays:   Arc<Overlays>,
	/// Where it may send direct datagrams (an endpoint that serves).
	permits:    Option<Arc<Permits>>,
	/// Waits for the UDP socket or a sidecar to take more, after a full
	/// buffer.
	writable:   Option<Writable>,
	/// When a failed send was last logged.
	last_error: Option<Instant>,
}

impl fmt::Debug for MuxSender {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("MuxSender")
	}
}

impl UdpSender for MuxSender {
	fn poll_send(
		self: Pin<&mut Self>,
		transmit: &Transmit<'_>,
		cx: &mut Context<'_>,
	) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		if let Some(relay) = &this.relay
			&& is_relayed(transmit.destination)
		{
			relay.send(transmit.destination, transmit.contents, transmit.segment_size);
			return Poll::Ready(Ok(()));
		}
		if let Some(sidecar) = this.sidecars.find(transmit.destination) {
			let now = this.sidecars.millis(Instant::now());
			sidecar.last_active.store(now, Ordering::Relaxed);
			loop {
				ready!(poll_writable(&mut this.writable, cx))?;
				match sidecar.try_send(transmit) {
					Ok(()) => return Poll::Ready(Ok(())),
					Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
						let sidecar = Arc::clone(&sidecar);
						this.writable = Some(Box::pin(async move { sidecar.socket.writable().await }));
					},
					Err(error) => {
						log_failed(&mut this.last_error, &error, transmit);
						return Poll::Ready(Ok(()));
					},
				}
			}
		}
		if let Some(sent) =
			this
				.overlays
				.send(transmit.destination, transmit.contents, transmit.segment_size)
		{
			// A datagram the overlay cannot carry is lost, as on the UDP
			// socket.
			if let Err(error) = sent {
				log_overlay_failed(&mut this.last_error, &error, transmit);
			}
			return Poll::Ready(Ok(()));
		}
		if let Some(permits) = &this.permits
			&& !permits.allows(transmit.destination, Instant::now())
		{
			// Dropped as a lost datagram: no permit (a probe an
			// unauthorised peer asked for).
			return Poll::Ready(Ok(()));
		}
		loop {
			ready!(poll_writable(&mut this.writable, cx))?;
			let udp = this.udp.current();
			match udp
				.io
				.try_io(Interest::WRITABLE, || udp.state.try_send((&udp.io).into(), transmit))
			{
				Ok(()) => return Poll::Ready(Ok(())),
				Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
					let udp = Arc::clone(&udp);
					this.writable = Some(Box::pin(async move { udp.io.writable().await }));
				},
				Err(error) => {
					log_failed(&mut this.last_error, &error, transmit);
					return Poll::Ready(Ok(()));
				},
			}
		}
	}

	fn max_transmit_segments(&self) -> NonZeroUsize {
		self.udp.current().state.max_gso_segments()
	}
}

/// A socket's wait for room after a full buffer ([`MuxSender::writable`]).
type Writable = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;

/// Waits out `writable`, if a full buffer left one.
fn poll_writable(writable: &mut Option<Writable>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
	if let Some(wait) = writable {
		let ready = ready!(wait.as_mut().poll(cx));
		*writable = None;
		ready?;
	}
	Poll::Ready(Ok(()))
}

#[cfg(test)]
mod tests {
	use std::{future::poll_fn, net::Ipv6Addr};

	use tokio::{net::UdpSocket, time::timeout};

	use super::*;
	use crate::overlay::Reach;

	/// How long a test waits for a datagram.
	const PATIENCE: Duration = Duration::from_secs(5);

	/// How long a test waits for a datagram that must not come.
	const SILENCE: Duration = Duration::from_millis(200);

	/// The port of a [`Fabric`]'s first socket.
	const FABRIC_PORT: u16 = 7000;

	/// A network in process: its sockets take the addresses it was given
	/// as their own, in the order they open, and carry datagrams to one
	/// another.
	struct Fabric {
		/// The addresses it reaches: its sockets' and others.
		reached: Vec<IpAddr>,
		/// The addresses its sockets take.
		homes:   Vec<IpAddr>,
		/// Its sockets, and what went nowhere.
		ends:    Arc<Ends>,
	}

	/// What a [`Fabric`]'s sockets share.
	#[derive(Default)]
	struct Ends {
		/// Each open socket's address, and what takes its datagrams.
		open: Mutex<Vec<(SocketAddr, Deliver)>>,
		/// What was sent to an address no socket has: where, and the bytes.
		lost: Mutex<Vec<(SocketAddr, Vec<u8>)>>,
	}

	/// A [`Fabric`]'s socket.
	struct FabricSocket {
		/// Where it is.
		addr: SocketAddr,
		/// What the fabric's sockets share.
		ends: Arc<Ends>,
	}

	impl Fabric {
		/// A fabric whose sockets take `homes`, and that reaches them and
		/// `others`.
		fn new(homes: &[&str], others: &[&str]) -> Arc<Self> {
			let parse = |texts: &[&str]| -> Vec<IpAddr> {
				texts
					.iter()
					.map(|text| text.parse().expect("address"))
					.collect()
			};
			let homes = parse(homes);
			let mut reached = parse(others);
			reached.extend(&homes);
			Arc::new(Self { reached, homes, ends: Arc::default() })
		}

		/// Where the `n`th socket of a family (0-based, in the order they
		/// open) is.
		fn home(&self, v6: bool, n: u16) -> SocketAddr {
			let ip = self
				.homes
				.iter()
				.filter(|ip| ip.is_ipv6() == v6)
				.nth(usize::from(n))
				.expect("a home for the socket");
			SocketAddr::new(*ip, FABRIC_PORT + n)
		}

		/// How many sockets are open.
		fn open(&self) -> usize {
			self.ends.open.lock().len()
		}

		/// What went nowhere since the last call.
		fn lost(&self) -> Vec<(SocketAddr, Vec<u8>)> {
			std::mem::take(&mut *self.ends.lost.lock())
		}
	}

	impl Overlay for Fabric {
		fn reaches(&self, ip: IpAddr) -> Reach {
			if self.reached.contains(&ip) {
				Reach::Yes
			} else {
				Reach::No
			}
		}

		fn socket(&self, ip: IpAddr, deliver: Deliver) -> io::Result<Arc<dyn OverlaySocket>> {
			let v6 = ip.is_ipv6();
			let mut open = self.ends.open.lock();
			let n = open.iter().filter(|(addr, _)| addr.is_ipv6() == v6).count();
			let addr = self.home(v6, u16::try_from(n).expect("a few sockets"));
			open.push((addr, deliver));
			Ok(Arc::new(FabricSocket { addr, ends: Arc::clone(&self.ends) }))
		}
	}

	impl OverlaySocket for FabricSocket {
		fn send(&self, to: SocketAddr, datagram: &[u8]) -> io::Result<()> {
			let deliver = self
				.ends
				.open
				.lock()
				.iter()
				.find(|(addr, _)| *addr == to)
				.map(|(_, deliver)| Arc::clone(deliver));
			match deliver {
				Some(deliver) => deliver(self.addr, datagram),
				None => self.ends.lost.lock().push((to, datagram.to_vec())),
			}
			Ok(())
		}
	}

	impl Drop for FabricSocket {
		fn drop(&mut self) {
			self.ends.open.lock().retain(|(addr, _)| *addr != self.addr);
		}
	}

	/// A [`Fabric`] added to the registry until it is dropped: a failing
	/// test leaves no overlay to the others.
	struct Joined(Arc<dyn Overlay>);

	impl Joined {
		/// Adds `fabric`.
		fn new(fabric: &Arc<Fabric>) -> Self {
			let overlay: Arc<dyn Overlay> = Arc::clone(fabric) as Arc<dyn Overlay>;
			overlay::add(Arc::clone(&overlay));
			Self(overlay)
		}

		/// Removes it now.
		fn leave(&self) {
			overlay::remove(&self.0);
		}
	}

	impl Drop for Joined {
		fn drop(&mut self) {
			self.leave();
		}
	}

	/// A mux on a fresh loopback socket.
	fn loopback_mux() -> (Mux, UdpHandle) {
		let socket = live::bind_udp(SocketAddr::from(([127, 0, 0, 1], 0))).expect("loopback binds");
		Mux::new(socket, None, None).expect("the mux registers")
	}

	/// What `mux` hands noq next: each datagram's sender and bytes.
	async fn noq_hears(mux: &mut Mux) -> Vec<(SocketAddr, Vec<u8>)> {
		const SLOT: usize = 64 * 1024;
		let mut storage = vec![0_u8; 4 * SLOT];
		let mut bufs: Vec<IoSliceMut<'_>> = storage.chunks_mut(SLOT).map(IoSliceMut::new).collect();
		let mut meta = [RecvMeta::default(); 4];
		let count = timeout(PATIENCE, poll_fn(|cx| mux.poll_recv(cx, &mut bufs, &mut meta)))
			.await
			.expect("noq hears a datagram")
			.expect("the receive succeeds");
		meta[..count]
			.iter()
			.zip(&bufs)
			.map(|(got, buf)| (got.addr, buf[..got.len].to_vec()))
			.collect()
	}

	/// Sends `contents` to `to` through `mux` as noq would.
	async fn noq_sends(mux: &Mux, to: SocketAddr, contents: &[u8]) {
		noq_sends_segments(mux, to, contents, None).await;
	}

	/// Sends `contents` to `to` through `mux` as noq would, as one GSO
	/// transmit of datagrams `segment_size` long when it is given.
	async fn noq_sends_segments(
		mux: &Mux,
		to: SocketAddr,
		contents: &[u8],
		segment_size: Option<usize>,
	) {
		let mut sender = mux.create_sender();
		let transmit = Transmit { destination: to, ecn: None, contents, segment_size, src_ip: None };
		poll_fn(|cx| sender.as_mut().poll_send(&transmit, cx))
			.await
			.expect("the send succeeds");
	}

	/// The next datagram `socket` receives, and its sender.
	async fn next_datagram(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
		let mut buf = [0_u8; 2048];
		let (len, from) = timeout(PATIENCE, socket.recv_from(&mut buf))
			.await
			.expect("a datagram arrives")
			.expect("the receive succeeds");
		(buf[..len].to_vec(), from)
	}

	/// STUN goes to `stun_rx`, probes to `punch_rx`, QUIC up to noq, and
	/// none leaks into another's way.
	#[tokio::test]
	async fn rfc_7983_demux_keeps_stun_and_probes_from_quic() {
		let (mut mux, handle) = loopback_mux();
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let stun_reply = stun::response([7; 12], peer_addr);
		let mut probe = PUNCH_MAGIC.to_vec();
		probe.extend_from_slice(&[0, 3, 1, 2, 3]);
		let quic = [0xc0; 64];
		for datagram in [&stun_reply[..], &probe[..], &quic[..]] {
			peer.send_to(datagram, handle.local_addr()).await.unwrap();
		}

		assert_eq!(noq_hears(&mut mux).await, vec![(peer_addr, quic.to_vec())]);
		let stun_rx = handle.stun_rx();
		let punch_rx = handle.punch_rx();
		let got = stun_rx.try_recv().expect("STUN set aside");
		assert_eq!((got.from, &got.data[..]), (peer_addr, &stun_reply[..]));
		let got = punch_rx.try_recv().expect("the probe set aside");
		assert_eq!((got.from, &got.data[..]), (peer_addr, &probe[..]));
		assert!(stun_rx.try_recv().is_err());
		assert!(punch_rx.try_recv().is_err());
	}

	/// A dual-stack socket's raw sends reach an IPv4 peer.
	#[tokio::test]
	async fn send_raw_reaches_ipv4_from_a_dual_stack_socket() {
		// A host without IPv6 has no dual-stack socket to test.
		let Ok(socket) = live::bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))) else {
			return;
		};
		let (_mux, handle) = Mux::new(socket, None, None).expect("the mux registers");
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();

		handle
			.send_raw(peer.local_addr().unwrap(), b"hello")
			.await
			.expect("the send succeeds");
		let (datagram, from) = next_datagram(&peer).await;
		assert_eq!(datagram, b"hello");
		assert_eq!(from, SocketAddr::from(([127, 0, 0, 1], handle.local_addr().port())));
	}

	/// A sidecar carries its peer's datagrams both ways, then, quiet for
	/// its idle time, goes and leaves the peer to the UDP socket.
	#[tokio::test]
	async fn sidecar_carries_its_peer_both_ways_until_idle() {
		let (mut mux, handle) = loopback_mux();
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let sidecar = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let sidecar_addr = sidecar.local_addr().unwrap();
		let idle = Duration::from_millis(300);
		handle.attach_sidecar(sidecar, peer_addr, idle);

		noq_sends(&mux, peer_addr, &[0xc1; 32]).await;
		assert_eq!(next_datagram(&peer).await, (vec![0xc1; 32], sidecar_addr));

		peer.send_to(&[0xc2; 40], sidecar_addr).await.unwrap();
		assert_eq!(noq_hears(&mut mux).await, vec![(peer_addr, vec![0xc2; 40])]);

		timeout(PATIENCE, async {
			while !handle.sidecars.peers.read().is_empty() {
				tokio::time::sleep(idle / 4).await;
			}
		})
		.await
		.expect("the idle sidecar goes");
		noq_sends(&mux, peer_addr, &[0xc3; 24]).await;
		assert_eq!(next_datagram(&peer).await, (vec![0xc3; 24], handle.local_addr()));
	}

	/// Two muxes on dual-stack sockets reach each other over an overlay,
	/// IPv4 and IPv6 peers alike: a GSO transmit arrives as its segments,
	/// from the sender's address in the family noq knows it by.
	#[tokio::test]
	async fn an_overlay_carries_datagrams_both_ways_with_the_senders_address() {
		let dual = || live::bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)));
		// A host without IPv6 has no dual-stack socket to test.
		let (Ok(first), Ok(second)) = (dual(), dual()) else {
			return;
		};
		let (mut one, one_handle) = Mux::new(first, None, None).expect("the mux registers");
		let (mut two, two_handle) = Mux::new(second, None, None).expect("the mux registers");
		let fabric =
			Fabric::new(&["192.0.2.171", "192.0.2.172", "2001:db8:7e57::1", "2001:db8:7e57::2"], &[]);
		let _joined = Joined::new(&fabric);
		let segments = [vec![1_u8; 20], vec![2; 20], vec![3; 7]];
		let gso = segments.concat();

		for v6 in [false, true] {
			// A socket's address as the dual-stack UDP socket's noq knows it.
			let noq_addr = |n: u16| match fabric.home(v6, n) {
				SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port()),
				other => other,
			};
			let (one_at, two_at) = (noq_addr(0), noq_addr(1));

			// The first mux's first datagram opens its socket; nobody is
			// at the other address yet, so it is lost on the overlay.
			noq_sends(&one, two_at, b"anybody").await;
			assert_eq!(fabric.lost(), vec![(fabric.home(v6, 1), b"anybody".to_vec())]);

			noq_sends(&two, one_at, b"hello").await;
			assert_eq!(noq_hears(&mut one).await, vec![(two_at, b"hello".to_vec())]);

			noq_sends_segments(&one, two_at, &gso, Some(20)).await;
			let heard = noq_hears(&mut two).await;
			assert_eq!(
				heard,
				segments
					.iter()
					.map(|s| (one_at, s.clone()))
					.collect::<Vec<_>>()
			);

			noq_sends_segments(&two, one_at, &gso, Some(20)).await;
			let heard = noq_hears(&mut one).await;
			assert_eq!(
				heard,
				segments
					.iter()
					.map(|s| (two_at, s.clone()))
					.collect::<Vec<_>>()
			);
		}
		assert_eq!(fabric.open(), 4, "one socket per mux and family");

		drop((one, one_handle, two, two_handle));
		assert_eq!(fabric.open(), 0, "the sockets close with their muxes");
	}

	/// An address no overlay reaches goes out the UDP socket while one is
	/// added, one it reaches does not, and after it was removed the UDP
	/// socket carries that too and the overlay's socket is closed.
	#[tokio::test]
	async fn an_overlay_takes_only_its_addresses_and_leaves_with_its_removal() {
		// A host without IPv6 has no loopback peer on it to test.
		let Ok(socket) = live::bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))) else {
			return;
		};
		let Ok(on_ipv6) = UdpSocket::bind("[::1]:0").await else {
			return;
		};
		let (mux, handle) = Mux::new(socket, None, None).expect("the mux registers");
		let on_ipv4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let on_ipv6_addr = on_ipv6.local_addr().unwrap();
		let port = handle.local_addr().port();
		let mapped = |addr: SocketAddr| match addr {
			SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port()),
			other => other,
		};
		// The overlay reaches the IPv6 loopback peer, and no other test sends
		// to that address.
		let fabric = Fabric::new(&["2001:db8:7e57::51"], &["::1"]);
		let joined = Joined::new(&fabric);

		noq_sends(&mux, mapped(on_ipv4.local_addr().unwrap()), b"not reached").await;
		assert_eq!(
			next_datagram(&on_ipv4).await,
			(b"not reached".to_vec(), SocketAddr::from(([127, 0, 0, 1], port)))
		);
		assert!(fabric.lost().is_empty());

		noq_sends(&mux, on_ipv6_addr, b"reached").await;
		assert_eq!(fabric.lost(), vec![(on_ipv6_addr, b"reached".to_vec())]);
		assert!(
			timeout(SILENCE, on_ipv6.recv_from(&mut [0_u8; 64]))
				.await
				.is_err(),
			"the UDP socket sent nothing"
		);
		assert_eq!(fabric.open(), 1);

		joined.leave();
		noq_sends(&mux, on_ipv6_addr, b"back").await;
		assert_eq!(
			next_datagram(&on_ipv6).await,
			(b"back".to_vec(), SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
		);
		assert!(fabric.lost().is_empty());
		assert_eq!(fabric.open(), 0, "the removed overlay's socket closed");
	}
}
