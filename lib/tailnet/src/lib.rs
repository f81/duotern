//! An embedded tailnet node for any application.
//!
//! A [`Tailnet`] is a node of a Tailscale network that lives inside the
//! process: it signs in on its own (through a browser, or a link opened on
//! another device), lists the computers of the tailnet, sends them UDP
//! datagrams (it is an [`Overlay`] of `stencil-net`) and logs in to them over
//! SSH ([`Tailnet::ssh`]), with no VPN slot and no Tailscale app on the
//! device. Each node has a state directory of its own, so a device may be
//! in several tailnets at once.
//!
//! The node is tsnet, Tailscale's Go library, built as a C shared library
//! (`libstencil_tailnet.so`) and loaded at run time on first use: packed in
//! the app on Android, and elsewhere the file `STENCIL_TAILNET_LIB` names,
//! for development. [`available`] says whether there is one without loading
//! it; nothing here starts anything before [`Tailnet::open`]. iOS and
//! Windows have none and compile all the same.
//!
//! The library keeps a node's status current and calls back from its own
//! threads; [`Tailnet::open`] takes a closure that is told when the
//! [`Status`] changed, and [`Tailnet::status`] reads the latest. What the
//! library logs goes to `tracing`, target `stencil_tailnet`.
//!
//! Native targets only.
#![cfg(native)]

mod ffi;
mod i18n;
mod ssh;
mod status;
mod udp;

use std::{
	ffi::{c_char, c_void},
	fmt, io,
	net::IpAddr,
	path::PathBuf,
	sync::{Arc, Weak},
	time::Duration,
};

use flume::Sender;
use parking_lot::{Mutex, RwLock};
use serde_json::json;
use status::{Current, Snapshot};
use stencil_i18n::tr;
use stencil_net::overlay::{Deliver, Overlay, OverlaySocket, Reach};

use self::{
	ffi::{Api, Failure},
	ssh::Asking,
	udp::Socket,
};
pub use self::{
	ssh::{Ask, Running, Ssh, SshLogin},
	status::{State, Status},
};

/// How long [`Tailnet::open`] waits for the node's first status: the library
/// sends it within a tenth of a second.
const FIRST_STATUS: Duration = Duration::from_secs(1);

/// Whether this build has the library: packed in the app (Android), or
/// named by `STENCIL_TAILNET_LIB` (development). Loads nothing.
pub fn available() -> bool {
	ffi::available()
}

/// The device's network may have changed (the app came to the front): every
/// node looks for new paths. Does nothing while no node was opened.
pub fn link_changed() {
	if let Some(api) = ffi::loaded() {
		// SAFETY: `stn_link_changed` takes nothing and may be called from
		// any thread.
		unsafe { (api.link_changed)() };
	}
}

/// Why a tailnet call failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// The library is not part of this build, or did not load.
	#[error("{0}")]
	Unavailable(String),
	/// The computer did not answer, or too late.
	#[error("{0}")]
	Unreachable(String),
	/// Nothing listens on the port.
	#[error("{0}")]
	Refused(String),
	/// The login was refused, or given up.
	#[error("{0}")]
	Denied(String),
	/// The computer's host key is not one the tailnet vouches for.
	#[error("{0}")]
	HostKey(String),
	/// The node is not up: it is signing in or starting.
	#[error("{}", tr!("error.not_running"))]
	NotRunning,
	/// The node or the connection was closed meanwhile.
	#[error("{}", tr!("error.closed"))]
	Closed,
	/// Anything else; the text says what failed.
	#[error("{0}")]
	Failed(String),
}

impl From<io::Error> for Error {
	fn from(error: io::Error) -> Self {
		Self::Failed(error.to_string())
	}
}

impl From<Error> for io::Error {
	fn from(error: Error) -> Self {
		let kind = match error {
			Error::Unavailable(_) => io::ErrorKind::Unsupported,
			Error::Unreachable(_) => io::ErrorKind::HostUnreachable,
			Error::Refused(_) => io::ErrorKind::ConnectionRefused,
			Error::Denied(_) => io::ErrorKind::PermissionDenied,
			Error::HostKey(_) => io::ErrorKind::InvalidData,
			Error::NotRunning => io::ErrorKind::NotConnected,
			Error::Closed => io::ErrorKind::ConnectionAborted,
			Error::Failed(_) => io::ErrorKind::Other,
		};
		Self::new(kind, error)
	}
}

/// How a node is set up.
#[derive(Clone, Debug)]
pub struct Config {
	/// The node's state directory: its key and login are kept there, so the
	/// node comes back signed in. One node per directory.
	pub dir:        PathBuf,
	/// The name the node asks for in the tailnet.
	pub name:       String,
	/// The application's name, which the control server shows.
	pub app:        String,
	/// What the device is called, as its owner knows it.
	pub device:     String,
	/// The device's operating system version.
	pub os_version: String,
	/// Another control server's URL; `None`: Tailscale's own.
	pub control:    Option<String>,
}

/// The node's side of the library's callbacks, lent to it as their context.
struct Shared {
	/// The latest status and what it reaches.
	current: RwLock<Current>,
	/// Told whenever the status changed.
	changed: Box<dyn Fn() + Send + Sync>,
	/// Signals the first status to [`Tailnet::open`].
	first:   Sender<()>,
}

impl Shared {
	/// A status snapshot `json` arrived.
	fn update(&self, json: &str) {
		let snapshot = match Snapshot::parse(json) {
			Ok(snapshot) => snapshot,
			Err(error) => {
				tracing::warn!(%error, "malformed tailnet status");
				return;
			},
		};
		let differs = self.current.write().apply(snapshot);
		let _ = self.first.try_send(());
		if differs {
			(self.changed)();
		}
	}
}

/// The library reports a node's status.
unsafe extern "C" fn status_callback(ctx: *mut c_void, json: *const c_char) {
	ffi::guard(|| {
		// SAFETY: the context is the one `Tailnet::open` lent, which stays
		// until `stn_close` returned, and the library calls only before that.
		let shared = unsafe { ffi::borrow::<Shared>(ctx) };
		// SAFETY: the library passes a NUL-terminated string, valid for the
		// call.
		if let Some(json) = unsafe { ffi::text_of(json) } {
			shared.update(&json);
		}
	});
}

/// One node of a tailnet, closed by [`Tailnet::close`], or when the last
/// [`Arc`] drops.
///
/// The closure given to [`Tailnet::open`] runs on the library's threads: it
/// must not drop the last reference to the node, which waits for those
/// threads to finish.
pub struct Tailnet {
	/// The library.
	pub(crate) api:  &'static Api,
	/// The library's handle.
	pub(crate) node: u64,
	/// The state shared with the library's callbacks.
	shared:          Arc<Shared>,
	/// The questions of the logins made through the node, for
	/// [`Tailnet::close`].
	asking:          Mutex<Vec<Weak<Asking>>>,
	/// The node itself, for the sockets it opens.
	me:              Weak<Self>,
}

impl Tailnet {
	/// Opens the node of `config`: the library starts it in the background,
	/// and it begins signing in at once when `config.dir` holds no login.
	/// `changed` is called, from another thread and with no lock held, each
	/// time the [`Status`] differs from the one before.
	///
	/// Waits for the node's first status (a tenth of a second), so that
	/// [`Tailnet::status`] and the [`Overlay`] answer for it at once.
	///
	/// # Errors
	/// [`Error::Unavailable`] when there is no library, else what the
	/// library says.
	pub fn open(
		config: &Config,
		changed: impl Fn() + Send + Sync + 'static,
	) -> Result<Arc<Self>, Error> {
		let api = ffi::api()?;
		let dir = config
			.dir
			.to_str()
			.ok_or_else(|| Error::Failed(tr!("error.state_dir").into_owned()))?;
		let text = json!({
			"dir": dir,
			"hostname": config.name,
			"app": config.app,
			"device": config.device,
			"os_version": config.os_version,
			"control": config.control.as_deref().unwrap_or_default(),
		});
		let text = ffi::c_string(&text.to_string())?;
		let (first, first_status) = flume::bounded(1);
		let shared =
			Arc::new(Shared { current: RwLock::default(), changed: Box::new(changed), first });
		let mut failure = Failure::new(api);
		// SAFETY: the configuration is NUL-terminated and valid through the
		// call; `status_callback` has the type `stn_status_fn` and its
		// context is lent until `stn_close` returned (`Drop`) or the call
		// failed; the error slot lives through the call.
		let node =
			unsafe { (api.open)(text.as_ptr(), status_callback, ffi::lend(&shared), failure.slot()) };
		let node = failure.handle(node).inspect_err(|_| {
			// SAFETY: no node exists, so the library keeps no context.
			unsafe { ffi::reclaim(&shared) };
		})?;
		let tailnet =
			Arc::new_cyclic(|me| Self { api, node, shared, asking: Mutex::default(), me: me.clone() });
		let _ = first_status.recv_timeout(FIRST_STATUS);
		Ok(tailnet)
	}

	/// The node's latest status.
	pub fn status(&self) -> Arc<Status> {
		Arc::clone(&self.shared.current.read().status)
	}

	/// Begins a new interactive login (the key expired, or the last one was
	/// given up): its link arrives as a [`Status`] with [`State::SignIn`].
	pub fn sign_in(&self) -> Result<(), Error> {
		let mut failure = Failure::new(self.api);
		// SAFETY: the node handle is ours; the error slot lives through the
		// call.
		let code = unsafe { (self.api.login)(self.node, failure.slot()) };
		failure.status(code).map(drop)
	}

	/// Signs the node out at the control server and leaves it waiting to
	/// sign in again. Blocks for up to five seconds.
	pub fn sign_out(&self) -> Result<(), Error> {
		let mut failure = Failure::new(self.api);
		// SAFETY: as in `sign_in`.
		let code = unsafe { (self.api.logout)(self.node, failure.slot()) };
		failure.status(code).map(drop)
	}

	/// Closes the node now, whoever still holds it, with its sockets and its
	/// logins (one that waits for an answer gives up): from then on it reaches
	/// nothing, its calls fail with [`Error::Closed`] and nothing is reported.
	/// Its state directory is free once this returned, which takes as long as
	/// the library needs to stop. Closing again does nothing. Not from the
	/// closure given to [`Tailnet::open`].
	pub fn close(&self) {
		for asking in self.asking.lock().drain(..) {
			if let Some(asking) = asking.upgrade() {
				asking.release();
			}
		}
		// SAFETY: closing is allowed from any thread and more than once: a
		// handle is never given out again.
		unsafe { (self.api.close)(self.node) };
		*self.shared.current.write() = Current::default();
	}
}

impl fmt::Debug for Tailnet {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Tailnet")
			.field("node", &self.node)
			.field("status", &self.status())
			.finish()
	}
}

impl Drop for Tailnet {
	fn drop(&mut self) {
		self.close();
		// SAFETY: `stn_close` returned, so the status is not reported any
		// more, and the context was lent once, by `open`.
		unsafe { ffi::reclaim(&self.shared) };
	}
}

impl Overlay for Tailnet {
	/// [`Reach::Yes`] while the node runs and `ip` is its own or one of its
	/// peers' addresses; [`Reach::Maybe`] for any address of the tailnet
	/// while it starts up the first time with a login saved and no failure
	/// to report, so that what connects meanwhile waits for the node.
	fn reaches(&self, ip: IpAddr) -> Reach {
		self.shared.current.read().reaches(ip)
	}

	fn socket(&self, ip: IpAddr, deliver: Deliver) -> io::Result<Arc<dyn OverlaySocket>> {
		let tailnet = self.me.upgrade().ok_or(Error::Closed)?;
		let socket = Socket::open(tailnet, ip.to_canonical().is_ipv6(), deliver)?;
		Ok(Arc::new(socket))
	}
}
