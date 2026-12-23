//! Networks a process is on by itself: no interface of the system carries
//! them, so the node endpoints' socket ([`Mux`](crate::punch::mux::Mux))
//! sends their addresses' datagrams through them instead.
//!
//! A tailnet that an embedded node joins (a phone has one VPN slot, and
//! Tailscale's own app may hold it) is one: the system knows nothing of its
//! addresses, only the node does. An [`Overlay`] says which addresses it
//! [`reaches`](Overlay::reaches) and opens [`OverlaySocket`]s on itself. The
//! process registers each with [`add`] while it is up and takes it away
//! with [`remove`]; every endpoint then sends the datagrams for an address
//! [`reaching`] finds one for through a socket of that overlay, and hears
//! what comes back like what a sidecar receives. Nothing changes for a
//! process that adds none, which is every desktop's: [`reaching`] then costs
//! one relaxed atomic load.

use std::{
	io,
	net::{IpAddr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use parking_lot::RwLock;

/// Takes each datagram an [`OverlaySocket`] receives: its sender and bytes.
///
/// Called from the overlay's own threads, once per datagram; it never
/// blocks, and drops a datagram nobody is left to hear.
pub type Deliver = Arc<dyn Fn(SocketAddr, &[u8]) + Send + Sync>;

/// How an [`Overlay`] stands to an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
	/// It is not one of its network's.
	No,
	/// It may be one of its network's: the network is still coming up, and
	/// the address is of the kind it gives out.
	Maybe,
	/// It is one of its network's.
	Yes,
}

/// A network a process is on by itself.
pub trait Overlay: Send + Sync {
	/// How `ip` stands to it: datagrams to an address it has ([`Reach::Yes`])
	/// or may have ([`Reach::Maybe`]) go over it instead of the system's
	/// network.
	///
	/// Asked for every datagram: it never blocks.
	fn reaches(&self, ip: IpAddr) -> Reach;

	/// A socket of `ip`'s family on it, for one endpoint, which takes what
	/// the socket receives through `deliver`.
	///
	/// # Errors
	/// While the network is not up; the endpoint asks again with a later
	/// datagram.
	fn socket(&self, ip: IpAddr, deliver: Deliver) -> io::Result<Arc<dyn OverlaySocket>>;
}

/// One endpoint's socket on an [`Overlay`]: it closes when the last
/// reference to it drops.
pub trait OverlaySocket: Send + Sync {
	/// Sends `datagram` to `to`, or drops it.
	///
	/// # Errors
	/// When the datagram was dropped; it never blocks.
	fn send(&self, to: SocketAddr, datagram: &[u8]) -> io::Result<()>;
}

/// The overlays added, in the order they were.
static OVERLAYS: RwLock<Vec<Arc<dyn Overlay>>> = RwLock::new(Vec::new());

/// The registry's version, read without its lock: the number of changes
/// ever made, shifted left once, with the low bit set while an overlay is
/// added. Zero until the first [`add`].
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Records that the registry (held for writing) now holds `overlays`.
fn publish(overlays: &[Arc<dyn Overlay>]) {
	let changes = (EPOCH.load(Ordering::Relaxed) >> 1) + 1;
	EPOCH.store((changes << 1) | u64::from(!overlays.is_empty()), Ordering::Relaxed);
}

/// Adds `overlay`: every endpoint's datagrams to an address it reaches go
/// over it from now on. Adding one that is added already changes nothing.
pub fn add(overlay: Arc<dyn Overlay>) {
	let mut overlays = OVERLAYS.write();
	if overlays.iter().any(|added| Arc::ptr_eq(added, &overlay)) {
		return;
	}
	overlays.push(overlay);
	publish(&overlays);
}

/// Removes `overlay`: the endpoints' sockets on it close with their next
/// datagram, and its addresses go out the system's network again.
pub fn remove(overlay: &Arc<dyn Overlay>) {
	let mut overlays = OVERLAYS.write();
	overlays.retain(|added| !Arc::ptr_eq(added, overlay));
	publish(&overlays);
}

/// The overlay datagrams to `ip` go over: the first added that surely has
/// it ([`Reach::Yes`]), else the first that may ([`Reach::Maybe`]).
///
/// One relaxed atomic load when none is added.
#[must_use]
pub fn reaching(ip: IpAddr) -> Option<Arc<dyn Overlay>> {
	if EPOCH.load(Ordering::Relaxed) & 1 == 0 {
		return None;
	}
	let overlays = OVERLAYS.read();
	let mut maybe = None;
	for overlay in overlays.iter() {
		match overlay.reaches(ip) {
			Reach::Yes => return Some(Arc::clone(overlay)),
			Reach::Maybe => {
				maybe.get_or_insert(overlay);
			},
			Reach::No => {},
		}
	}
	maybe.cloned()
}

/// The registry's version ([`EPOCH`]): zero while no overlay was ever
/// added, so an endpoint checks nothing more until then; it differs from
/// what an endpoint saw last once an overlay came or went.
pub(crate) fn epoch() -> u64 {
	EPOCH.load(Ordering::Relaxed)
}

/// Whether `overlay` is added.
pub(crate) fn contains(overlay: &Arc<dyn Overlay>) -> bool {
	OVERLAYS
		.read()
		.iter()
		.any(|added| Arc::ptr_eq(added, overlay))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An overlay that has a fixed set of addresses, may have another, and
	/// has no sockets.
	struct Reaches(Vec<IpAddr>, Vec<IpAddr>);

	impl Overlay for Reaches {
		fn reaches(&self, ip: IpAddr) -> Reach {
			if self.0.contains(&ip) {
				Reach::Yes
			} else if self.1.contains(&ip) {
				Reach::Maybe
			} else {
				Reach::No
			}
		}

		fn socket(&self, _: IpAddr, _: Deliver) -> io::Result<Arc<dyn OverlaySocket>> {
			Err(io::ErrorKind::Unsupported.into())
		}
	}

	fn ip(text: &str) -> IpAddr {
		text.parse().expect("address")
	}

	/// The overlay `reaching` finds for `text`, as one of `overlays`.
	fn found(text: &str, overlays: &[&Arc<dyn Overlay>]) -> Option<usize> {
		let overlay = reaching(ip(text))?;
		overlays
			.iter()
			.position(|candidate| Arc::ptr_eq(candidate, &overlay))
	}

	/// The first overlay added that reaches an address wins, an overlay is
	/// added once however often, and a removed one reaches nothing.
	#[test]
	fn the_first_added_overlay_that_reaches_an_address_carries_it_until_removed() {
		let first: Arc<dyn Overlay> =
			Arc::new(Reaches(vec![ip("192.0.2.181"), ip("192.0.2.182")], vec![]));
		let second: Arc<dyn Overlay> =
			Arc::new(Reaches(vec![ip("192.0.2.182"), ip("192.0.2.183")], vec![]));
		let both = [&first, &second];
		assert!(reaching(ip("192.0.2.181")).is_none());

		add(Arc::clone(&first));
		add(Arc::clone(&second));
		add(Arc::clone(&first));
		assert_eq!(found("192.0.2.181", &both), Some(0));
		assert_eq!(found("192.0.2.182", &both), Some(0));
		assert_eq!(found("192.0.2.183", &both), Some(1));
		assert_eq!(found("192.0.2.184", &both), None);
		assert!(contains(&first) && contains(&second));

		remove(&first);
		assert_eq!(found("192.0.2.181", &both), None);
		assert_eq!(found("192.0.2.182", &both), Some(1));
		assert!(!contains(&first));

		remove(&second);
		assert_eq!(found("192.0.2.182", &both), None);
		assert!(!contains(&second));
	}

	/// An overlay that surely has an address wins over an earlier one that
	/// only may; with none sure, the first that may wins.
	#[test]
	fn an_overlay_that_surely_has_an_address_wins_over_one_that_may() {
		let waiting: Arc<dyn Overlay> =
			Arc::new(Reaches(vec![], vec![ip("192.0.2.191"), ip("192.0.2.192"), ip("192.0.2.193")]));
		let running: Arc<dyn Overlay> =
			Arc::new(Reaches(vec![ip("192.0.2.192"), ip("192.0.2.194")], vec![ip("192.0.2.193")]));
		let also_waiting: Arc<dyn Overlay> = Arc::new(Reaches(vec![], vec![ip("192.0.2.191")]));
		let all = [&waiting, &running, &also_waiting];
		add(Arc::clone(&waiting));
		add(Arc::clone(&running));
		add(Arc::clone(&also_waiting));

		assert_eq!(found("192.0.2.192", &all), Some(1), "a sure one beats an earlier maybe");
		assert_eq!(found("192.0.2.194", &all), Some(1));
		assert_eq!(found("192.0.2.191", &all), Some(0), "none sure: the first that may");
		assert_eq!(found("192.0.2.193", &all), Some(0));
		assert_eq!(found("192.0.2.195", &all), None);

		remove(&waiting);
		remove(&running);
		remove(&also_waiting);
		assert_eq!(found("192.0.2.191", &all), None);
	}
}
