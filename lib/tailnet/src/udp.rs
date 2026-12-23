//! Datagrams over a node: a UDP socket on its own tailnet address.
//!
//! The library names an address by 18 bytes: the 16 of an IPv6 address
//! (IPv4 ones mapped, `::ffff:a.b.c.d`), then the port, big-endian.

use std::{
	ffi::c_void,
	io,
	net::{IpAddr, SocketAddr},
	slice,
	sync::Arc,
};

use stencil_i18n::tr;
use stencil_net::overlay::{Deliver, OverlaySocket};

use crate::{
	Error, Tailnet,
	ffi::{self, Failure},
};

/// The bytes of an address on the library's side.
const ADDR_LEN: usize = 18;

/// `addr` as the library writes an address.
pub fn encode(addr: SocketAddr) -> [u8; ADDR_LEN] {
	let ip = match addr.ip() {
		IpAddr::V4(v4) => v4.to_ipv6_mapped(),
		IpAddr::V6(v6) => v6,
	};
	let mut bytes = [0; ADDR_LEN];
	bytes[..16].copy_from_slice(&ip.octets());
	bytes[16..].copy_from_slice(&addr.port().to_be_bytes());
	bytes
}

/// The address the library wrote in `bytes`: an IPv4 one comes out as such.
pub fn decode(bytes: &[u8; ADDR_LEN]) -> SocketAddr {
	let mut octets = [0; 16];
	octets.copy_from_slice(&bytes[..16]);
	let port = u16::from_be_bytes([bytes[16], bytes[17]]);
	SocketAddr::new(IpAddr::from(octets).to_canonical(), port)
}

/// What a socket's callback needs: where datagrams go.
struct Context {
	/// Takes each datagram with its sender.
	deliver: Deliver,
}

/// A socket on a node's tailnet address, closed on drop.
pub struct Socket {
	/// The node, which stays open as long as one of its sockets does: the
	/// library closes a node's sockets with it, and a callback may be running
	/// until then.
	tailnet: Arc<Tailnet>,
	/// The library's handle.
	handle:  u64,
	/// The context lent to the library for `packet`.
	context: Arc<Context>,
}

impl Socket {
	/// Opens a socket of `tailnet` on its address of one family, delivering
	/// what arrives to `deliver`.
	///
	/// # Errors
	/// [`Error::NotRunning`] while the node is not up or lacks an address of
	/// that family.
	pub fn open(tailnet: Arc<Tailnet>, v6: bool, deliver: Deliver) -> Result<Self, Error> {
		let api = tailnet.api;
		let context = Arc::new(Context { deliver });
		let mut failure = Failure::new(api);
		// SAFETY: the node handle is the open node's, `packet` has the type
		// `stn_packet_fn` and the context it gets back is lent until
		// `stn_udp_close` returned (`Drop`) or the call failed; the error slot
		// lives through the call.
		let handle = unsafe {
			(api.udp_open)(tailnet.node, i32::from(v6), packet, ffi::lend(&context), failure.slot())
		};
		let handle = failure.handle(handle).inspect_err(|_| {
			// SAFETY: no socket exists, so the library keeps no context.
			unsafe { ffi::reclaim(&context) };
		})?;
		Ok(Self { tailnet, handle, context })
	}
}

impl OverlaySocket for Socket {
	fn send(&self, to: SocketAddr, datagram: &[u8]) -> io::Result<()> {
		let Ok(len) = i32::try_from(datagram.len()) else {
			return Err(io::ErrorKind::InvalidInput.into());
		};
		let to = encode(to);
		// SAFETY: the socket is open until `drop`; `to` holds the 18 bytes of
		// an address and `datagram` `len` bytes, both valid through the call,
		// which only reads them.
		let sent =
			unsafe { (self.tailnet.api.udp_send)(self.handle, to.as_ptr(), datagram.as_ptr(), len) };
		if sent < 0 {
			return Err(io::Error::other(tr!("udp.dropped").into_owned()));
		}
		Ok(())
	}
}

impl Drop for Socket {
	fn drop(&mut self) {
		// SAFETY: the handle is ours and not closed yet.
		unsafe { (self.tailnet.api.udp_close)(self.handle) };
		// SAFETY: `stn_udp_close` returned, so `packet` is not called again,
		// and the context was lent once, by `open`.
		unsafe { ffi::reclaim(&self.context) };
	}
}

/// A datagram arrived: hands it to the socket's `deliver`.
unsafe extern "C" fn packet(ctx: *mut c_void, from: *const u8, data: *const u8, len: i32) {
	ffi::guard(|| {
		let Ok(len) = usize::try_from(len) else {
			return;
		};
		if from.is_null() || (data.is_null() && len > 0) {
			return;
		}
		// SAFETY: the context is the one `open` lent, which stays until
		// `stn_udp_close` returned, and the library calls only before that.
		let context = unsafe { ffi::borrow::<Context>(ctx) };
		// SAFETY: the library passes an address of 18 bytes, valid for the call.
		let from = decode(unsafe { &*from.cast::<[u8; ADDR_LEN]>() });
		let data: &[u8] = if len == 0 {
			&[]
		} else {
			// SAFETY: the library passes `len` bytes at `data`, valid for the
			// call.
			unsafe { slice::from_raw_parts(data, len) }
		};
		(context.deliver)(from, data);
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ipv4_travels_mapped() {
		let addr: SocketAddr = "100.97.1.2:8376".parse().unwrap();
		let bytes = encode(addr);
		assert_eq!(bytes[..10], [0; 10]);
		assert_eq!(bytes[10..12], [0xff, 0xff]);
		assert_eq!(bytes[12..16], [100, 97, 1, 2]);
		assert_eq!(bytes[16..], 8376u16.to_be_bytes());
		assert_eq!(decode(&bytes), addr);
	}

	#[test]
	fn ipv6_travels_as_it_is() {
		let addr: SocketAddr = "[fd7a:115c:a1e0::5]:443".parse().unwrap();
		let bytes = encode(addr);
		assert_eq!(bytes[..2], [0xfd, 0x7a]);
		assert_eq!(bytes[16..], [0x01, 0xbb]);
		assert_eq!(decode(&bytes), addr);
	}

	#[test]
	fn mapped_sender_is_an_ipv4_address() {
		let from = SocketAddr::new("::ffff:10.0.0.9".parse().unwrap(), 5);
		assert_eq!(decode(&encode(from)), "10.0.0.9:5".parse().unwrap());
	}
}
