//! The private networks a direct address can be on — Tailscale and
//! Cloudflare Mesh — told apart by the interface that carries it, never by
//! its range alone: Mesh hands out `100.96.0.0/12` (or a private range its
//! admin picks, `100.64.0.0/10` included), which lies inside Tailscale's
//! `100.64.0.0/10`, and on macOS both are a `utun`.
//!
//! An interface is Tailscale's when it is named `tailscale…` (`tailscale0`
//! on Linux, the adapter `Tailscale` on Windows) or is a `utun` holding a
//! tailnet IPv6 address (`fd7a:115c:a1e0::/48`, which Tailscale gives every
//! node). It is Mesh's — the Cloudflare One Client's — when it is named
//! `CloudflareWARP` (Linux, Windows) or is a `utun` holding a Cloudflare
//! IPv6 address (`2606:4700::/32`, which the client gives every
//! registration). Only addresses the network hands out count as on it:
//! tailnet ones on Tailscale's interface, private IPv4 ones (RFC 1918 and
//! CGNAT, where device IPs come from) on Mesh's.
//!
//! What it means for a connection: Tailscale says who a peer is
//! ([`crate::tailscale::whois`]) when one arrives over its interface
//! ([`Interfaces::carrying`]); Mesh says nothing of who connects, so its
//! peers log in with SSH keys. A client asks which network the system
//! sends a host's packets over ([`Interfaces::toward`]), and a host offers
//! its address on each ([`Interfaces::addresses`]).
//!
//! A tailnet the process joined itself is no interface of the system's: an
//! [`overlay`] carries its addresses, and `toward` says Tailscale for each
//! of them without asking the system.

use std::{
	fmt,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
};

use stencil_i18n::tr;

use crate::{overlay, tailscale};

/// The first segments of the IPv6 addresses that mark a `utun` as
/// Tailscale's.
const TAILNET_V6: [u16; 3] = [0xfd7a, 0x115c, 0xa1e0];
/// The first segments of the IPv6 addresses that mark a `utun` as the
/// Cloudflare One Client's.
const CLOUDFLARE_V6: [u16; 2] = [0x2606, 0x4700];
/// The address every Cloudflare One Client shares when its organization
/// does not give each device one of its own: nobody reaches a device there.
#[cfg(hosts)]
const SHARED_WARP: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 2);

/// A private network a direct address can be on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
	/// A tailnet.
	Tailscale,
	/// Cloudflare Mesh: the Cloudflare One Client's device IPs.
	Mesh,
}

impl Network {
	/// Every network, in the order a host offers its addresses on them.
	#[cfg(hosts)]
	pub const ALL: [Self; 2] = [Self::Tailscale, Self::Mesh];

	/// The network of interface `name`, as `listed` (every interface's
	/// addresses) shows it.
	fn of_interface(name: &str, listed: &[(String, IpAddr)]) -> Option<Self> {
		let named = |prefix: &str| {
			name
				.get(..prefix.len())
				.is_some_and(|start| start.eq_ignore_ascii_case(prefix))
		};
		let utun_holding = |prefix: &[u16]| {
			name.starts_with("utun")
				&& listed.iter().any(|(other, ip)| {
					other == name
						&& matches!(ip.to_canonical(), IpAddr::V6(v6) if v6.segments().starts_with(prefix))
				})
		};
		if named("tailscale") || utun_holding(&TAILNET_V6) {
			Some(Self::Tailscale)
		} else if named("CloudflareWARP") || utun_holding(&CLOUDFLARE_V6) {
			Some(Self::Mesh)
		} else {
			None
		}
	}

	/// Whether the network hands out addresses like `ip`.
	fn hands_out(self, ip: IpAddr) -> bool {
		match (self, ip.to_canonical()) {
			(Self::Tailscale, ip) => tailscale::is_tailnet(ip),
			(Self::Mesh, IpAddr::V4(v4)) => {
				let [a, b, ..] = v4.octets();
				v4.is_private() || (a == 100 && b & 0xc0 == 64)
			},
			(Self::Mesh, IpAddr::V6(_)) => false,
		}
	}
}

impl fmt::Display for Network {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&match self {
			Self::Tailscale => tr!("network.tailscale"),
			Self::Mesh => tr!("network.mesh"),
		})
	}
}

/// This machine's addresses on a [`Network`], from one listing of its
/// interfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Interfaces(Vec<(Network, IpAddr)>);

impl Interfaces {
	/// The interfaces now; none when they cannot be listed.
	pub fn current() -> Self {
		let listed: Vec<(String, IpAddr)> = stencil_os::net::addresses()
			.unwrap_or_default()
			.into_iter()
			.map(|address| (address.interface, address.ip))
			.collect();
		Self::of(&listed)
	}

	/// The addresses of `listed` (interface name, address) that are on a
	/// network: [`Interfaces::current`] for a listing taken elsewhere (a
	/// test's).
	pub fn of(listed: &[(String, IpAddr)]) -> Self {
		let on = listed.iter().filter_map(|(name, ip)| {
			Network::of_interface(name, listed)
				.filter(|network| network.hands_out(*ip))
				.map(|network| (network, ip.to_canonical()))
		});
		Self(on.collect())
	}

	/// The network carrying this machine's address `local`: the one a
	/// connection addressed to it came in over, as far as the system keeps
	/// other interfaces' packets off it (a host that routes for others, or
	/// accepts spoofed sources on its LAN, does not).
	pub fn carrying(&self, local: IpAddr) -> Option<Network> {
		let local = local.to_canonical();
		self
			.0
			.iter()
			.find(|(_, ip)| *ip == local)
			.map(|&(network, _)| network)
	}

	/// The network the system sends packets for `dest` over, when `dest` is
	/// an address that network hands out: the source address of a UDP
	/// socket connected there (connecting sends nothing) is on it. `None`
	/// without a route, and for an address the network does not hand out
	/// even when it carries everything (a Tailscale exit node, the
	/// Cloudflare One Client tunneling all traffic). An address an
	/// [`overlay`] reaches is Tailscale's, whatever the system's routes say.
	pub fn toward(&self, dest: SocketAddr) -> Option<Network> {
		let dest = SocketAddr::new(dest.ip().to_canonical(), dest.port());
		if overlay::reaching(dest.ip()).is_some() {
			return Some(Network::Tailscale);
		}
		let any = if dest.is_ipv4() {
			SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
		} else {
			SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
		};
		let socket = UdpSocket::bind(any).ok()?;
		socket.connect(dest).ok()?;
		self.route(socket.local_addr().ok()?.ip(), dest.ip())
	}

	/// [`Self::toward`] for a route from this machine's `source` to `dest`.
	fn route(&self, source: IpAddr, dest: IpAddr) -> Option<Network> {
		self
			.carrying(source)
			.filter(|network| network.hands_out(dest))
	}

	/// This machine's addresses on `network` that its peers there can
	/// reach, IPv4 first.
	#[cfg(hosts)]
	pub fn addresses(&self, network: Network) -> impl Iterator<Item = IpAddr> + '_ {
		let family = move |v4: bool| {
			self
				.0
				.iter()
				.filter(move |&&(on, ip)| on == network && ip.is_ipv4() == v4 && ip != SHARED_WARP)
				.map(|&(_, ip)| ip)
		};
		family(true).chain(family(false))
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use super::*;

	fn ip(text: &str) -> IpAddr {
		text.parse().expect("address")
	}

	/// A Linux box on both networks, a Mac on both (two `utun`s) beside a
	/// third VPN's `utun` with a CGNAT address, and a LAN.
	fn listed() -> Vec<(String, IpAddr)> {
		[
			("lo", "127.0.0.1"),
			("en0", "192.168.1.20"),
			("en0", "100.64.0.1"),
			("tailscale0", "100.101.102.103"),
			("tailscale0", "fe80::1"),
			("tailscale0", "fd7a:115c:a1e0::5"),
			("Tailscale", "100.64.0.6"),
			("CloudflareWARP", "100.96.0.7"),
			("utun4", "100.75.11.15"),
			("utun4", "fd7a:115c:a1e0::8134:b0f"),
			("utun5", "100.96.3.4"),
			("utun5", "2606:4700:cf1:1000::3"),
			("utun6", "100.70.0.9"),
		]
		.into_iter()
		.map(|(name, addr)| (name.to_owned(), ip(addr)))
		.collect()
	}

	#[test]
	fn interfaces_are_told_apart_by_name_or_the_ipv6_they_hold_not_by_range() {
		let interfaces = Interfaces::of(&listed());
		let on = |addr: &str| interfaces.carrying(ip(addr));
		assert_eq!(on("100.101.102.103"), Some(Network::Tailscale));
		assert_eq!(on("fd7a:115c:a1e0::5"), Some(Network::Tailscale));
		assert_eq!(on("100.64.0.6"), Some(Network::Tailscale), "Windows' adapter");
		assert_eq!(on("100.75.11.15"), Some(Network::Tailscale));
		assert_eq!(on("::ffff:100.75.11.15"), Some(Network::Tailscale));
		assert_eq!(on("100.96.0.7"), Some(Network::Mesh));
		// A Mesh IP inside Tailscale's range, on the Cloudflare `utun`.
		assert_eq!(on("100.96.3.4"), Some(Network::Mesh));
		// Another VPN's `utun` with a tailnet-range address is neither.
		assert_eq!(on("100.70.0.9"), None);
		// Off-network addresses on a network's interface, and CGNAT
		// addresses elsewhere, are not on it.
		assert_eq!(on("fe80::1"), None);
		assert_eq!(on("2606:4700:cf1:1000::3"), None);
		assert_eq!(on("100.64.0.1"), None);
		assert_eq!(on("192.168.1.20"), None);
		assert_eq!(on("10.9.9.9"), None);
	}

	#[test]
	fn a_route_counts_only_toward_addresses_its_network_hands_out() {
		let interfaces = Interfaces::of(&listed());
		let route = |source: &str, dest: &str| interfaces.route(ip(source), ip(dest));
		assert_eq!(route("100.75.11.15", "100.100.1.1"), Some(Network::Tailscale));
		assert_eq!(route("100.96.3.4", "100.96.9.9"), Some(Network::Mesh));
		assert_eq!(route("100.96.3.4", "10.20.0.4"), Some(Network::Mesh));
		// An exit node or a full tunnel carries the Internet too.
		assert_eq!(route("100.75.11.15", "1.1.1.1"), None);
		assert_eq!(route("100.96.3.4", "1.1.1.1"), None);
		assert_eq!(route("192.168.1.20", "192.168.1.1"), None);
		// Without a device IP of its own, a Mesh client still sends there.
		let shared = Interfaces::of(&[(String::from("CloudflareWARP"), ip("172.16.0.2"))]);
		assert_eq!(shared.route(ip("172.16.0.2"), ip("100.96.0.7")), Some(Network::Mesh));
	}

	/// An overlay that reaches a fixed set of addresses and has no sockets.
	struct Reaches(Vec<IpAddr>);

	impl overlay::Overlay for Reaches {
		fn reaches(&self, ip: IpAddr) -> overlay::Reach {
			if self.0.contains(&ip) {
				overlay::Reach::Yes
			} else {
				overlay::Reach::No
			}
		}

		fn socket(
			&self,
			_: IpAddr,
			_: overlay::Deliver,
		) -> std::io::Result<Arc<dyn overlay::OverlaySocket>> {
			Err(std::io::ErrorKind::Unsupported.into())
		}
	}

	#[test]
	fn an_address_an_overlay_reaches_is_tailscales_only_while_it_is_added() {
		let interfaces = Interfaces::default();
		let toward = |addr: &str| interfaces.toward(addr.parse().expect("socket address"));
		let reached = ["192.0.2.173:8376", "[::ffff:192.0.2.173]:8376", "[2001:db8:7e57:1::9]:8376"];
		let tailnet: Arc<dyn overlay::Overlay> =
			Arc::new(Reaches(vec![ip("192.0.2.173"), ip("2001:db8:7e57:1::9")]));
		for addr in reached {
			assert_eq!(toward(addr), None, "{addr} before the overlay is added");
		}

		overlay::add(Arc::clone(&tailnet));
		for addr in reached {
			assert_eq!(toward(addr), Some(Network::Tailscale), "{addr} while it is added");
		}
		assert_eq!(toward("192.0.2.174:8376"), None, "an address it does not reach");

		overlay::remove(&tailnet);
		for addr in reached {
			assert_eq!(toward(addr), None, "{addr} after the overlay is removed");
		}
	}

	#[test]
	#[cfg(hosts)]
	fn a_host_offers_reachable_addresses_ipv4_first() {
		let interfaces = Interfaces::of(&listed());
		let offered = |network| interfaces.addresses(network).collect::<Vec<_>>();
		assert_eq!(offered(Network::Tailscale), [
			ip("100.101.102.103"),
			ip("100.64.0.6"),
			ip("100.75.11.15"),
			ip("fd7a:115c:a1e0::5"),
			ip("fd7a:115c:a1e0::8134:b0f"),
		]);
		assert_eq!(offered(Network::Mesh), [ip("100.96.0.7"), ip("100.96.3.4")]);
		let shared = Interfaces::of(&[(String::from("CloudflareWARP"), ip("172.16.0.2"))]);
		assert_eq!(shared.addresses(Network::Mesh).next(), None);
	}
}
